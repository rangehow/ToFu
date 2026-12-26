/**
 * Tofu Browser Bridge — Background Service Worker.
 * Composes worker lifecycle owners and Chrome/page command handlers.
 * The running version comes from manifest.json.
 *
 * Single-endpoint architecture:
 *   Every poll is a POST to /api/browser/poll with:
 *     Body:     { results: [{id, result, error}, ...] }
 *     Response: { commands: [{id, type, params}, ...] }
 *
 *   Results are piggy-backed on the next poll request.
 *   Connection lifecycle and receipt settlement live in worker/.
 */

importScripts(
  'worker/command-timeouts.generated.js',
  'worker/server-url.js',
  'worker/security-guards.js',
  'worker/main-document.js',
  'worker/result-outbox.js',
  'worker/command-execution.js',
  'worker/poll-transport.js',
);

// ══════════════════════════════════════════
//  Configuration
// ══════════════════════════════════════════

const FETCH_TIMEOUT    = 12000;   // Abort fetch after 12s (server long-polls 8s)
const POLL_INTERVAL    = 0;       // 0ms gap between long-polls (server blocks 8s, so no busy-loop)
const POLL_RETRY_DELAY = 3000;    // ms to wait after an error before retrying
// 401 handling: a wrong/missing bridge secret will NEVER succeed, so retrying
// at a fixed cadence just floods the server's auth log (measured ~400 401s per
// hour on 2026-08-01 from this very loop). Back off exponentially and park at a
// slow probe — the parked probe keeps self-healing alive for the case where the
// secret is fixed server-side, without the log spam.
const AUTH_RETRY_BASE_DELAY = 9000;    // first 401 retry (~POLL_RETRY_DELAY × 3)
const AUTH_RETRY_MAX_DELAY  = 300000;  // parked probe cadence (5 min)
const AUTH_GIVE_UP_AFTER    = 5;       // consecutive 401s → needs-re-pair state
const UPGRADE_RETRY_DELAY   = 300000;  // old protocol cannot heal by busy retry
// COMMAND_TIMEOUT and COMMAND_TIMEOUT_OVERRIDES are loaded from
// worker/command-timeouts.generated.js (contracts/browser_command_timeouts_v1.json).
const PROTOCOL_VERSION = 2;
const BROWSER_CAPABILITIES = [
  'tabs', 'navigate', 'read', 'snapshot', 'snapshot_identity', 'click', 'drag', 'som_overlay',
  'fill', 'press', 'select', 'scroll', 'wait', 'execute', 'iframes', 'frame_authority',
  'network_capture', 'network_body', 'deep_collect', 'research_hints', 'research_origin_guard',
  'devtools_console', 'js_debugger',
  'upload', 'file_export', 'downloads', 'screenshot', 'cookie_match', 'cookie_presence',
  'batch', 'dialog', 'form_inspect', 'hover', 'shadow_dom',
];
// Auto re-pair (owner decree 2026-08-04): the extension must NEVER send the
// user hunting for a bridge secret. A 401 kicks a silent re-pair ladder that
// mints a fresh agents:bridge key through the user's OWN Tofu session (an
// open Tofu tab's page context — already authenticated, the same grant the
// panel's mint button makes). With no Tofu tab open a hidden background tab
// is tried at most once per REPAIR_TAB_COOLDOWN; a FOREGROUND tab only ever
// opens from the popup's re-pair button (a real user gesture).
const REPAIR_TAB_COOLDOWN = 30 * 60 * 1000;  // hidden-tab repair, twice/hour cap
// chrome.storage.session survives a service-worker kill but not a browser
// restart — exactly the ledger the hidden repair tab needs: the in-memory
// ladder dies with the worker, and without this record the half-opened tab
// id is forgotten and the tab stays blank forever.
const REPAIR_TAB_SESSION_KEY = 'autoRepairHiddenTabId';
// Search/research tabs are disposable command resources. Own each create through its command scope; retain exact owned IDs
// across MV3 worker restarts, never discover ownership from a blank URL.
const TEMPORARY_TAB_SESSION_KEY = 'temporarySearchTabIds';
const TEMPORARY_TAB_CLEANUP_TIMEOUT_MS = 5000;
const _temporaryTabIds = new Set();
let _temporaryTabLedgerTail = Promise.resolve();
let _temporaryTabRecovery = null;
// Tabs THIS extension opened for automation, as opposed to tabs the owner
// opened. The server targets only these for tab_id-less actions, so an
// implicit read/click/navigation can never take over the page the human is
// working in (the Tofu chat included). Session storage, not memory: an MV3
// worker restart must not turn the agent's own tab into a "user tab".
const AUTOMATION_TAB_SESSION_KEY = 'automationTabIds';
const AUTOMATION_TAB_LEDGER_MAX = 32;
const _automationTabIds = new Set();
const _forgottenAutomationTabIds = new Set();
let _automationTabLedgerTail = Promise.resolve();
let _automationTabRestore = null;

// ══════════════════════════════════════════
//  State
// ══════════════════════════════════════════

const SAVED_SERVERS_MAX = 8;

let SERVER_URL = '';
let identityHydrated = false;
let pollingAfterIdentity = false;
let CLIENT_ID = '';               // Stable per-device client identifier
let PROFILE_NAME = '';
let BRIDGE_SECRET = '';           // Owner-scoped agents:bridge credential for current SERVER_URL origin
let BRIDGE_SECRETS_BY_ORIGIN = {}; // origin -> agents:bridge credential (isolated per server origin)
let SAVED_SERVERS = [];           // Bounded recent normalized server URLs (up to SAVED_SERVERS_MAX)
let _repairInFlight = false;      // one repair ladder at a time
let _lastRepairTabAt = 0;         // last repair that had to OPEN a tab

function _serverOriginKey(url) {
  if (typeof url !== 'string' || !url.trim()) return '';
  try {
    const parsed = new URL(url);
    if (!['http:', 'https:'].includes(parsed.protocol)) return '';
    return parsed.origin;
  } catch (_) {
    return '';
  }
}

function _normalizeBridgeSecretsByOrigin(raw) {
  const out = {};
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return out;
  for (const [key, value] of Object.entries(raw)) {
    const origin = _serverOriginKey(key);
    if (origin && typeof value === 'string' && value.trim()) {
      out[origin] = value.trim();
    }
  }
  return out;
}

function _normalizeSavedServers(list) {
  if (!Array.isArray(list)) return [];
  const out = [];
  const seen = new Set();
  for (const item of list) {
    if (typeof item !== 'string') continue;
    const normalized = normalizeTofuServerUrl(item, { baseUrl: item });
    if (!normalized.ok || seen.has(normalized.url)) continue;
    seen.add(normalized.url);
    out.push(normalized.url);
    if (out.length >= SAVED_SERVERS_MAX) break;
  }
  return out;
}

function _rememberSavedServer(url, persist = true) {
  const normalized = normalizeTofuServerUrl(url, { baseUrl: url });
  if (!normalized.ok) return;
  const next = [normalized.url, ...SAVED_SERVERS.filter(u => u !== normalized.url)]
    .slice(0, SAVED_SERVERS_MAX);
  const unchanged = next.length === SAVED_SERVERS.length
    && next.every((value, idx) => value === SAVED_SERVERS[idx]);
  SAVED_SERVERS = next;
  if (persist && !unchanged) {
    try {
      chrome.storage.local.set({ savedServers: [...SAVED_SERVERS] });
    } catch (_) {}
  }
}

// Chromium major version (parsed once at load). Reported to the server on every
// poll so the Tofu UI can surface Chrome 142+ "Local Network Access" prompt
// guidance — those prompts fire on the browser RUNNING the extension, so the
// version must come from HERE, not the (possibly different) UI viewer's UA.
let CHROME_MAJOR = 0;
try {
  const _cm = (navigator.userAgent || '').match(/Chrom(?:e|ium)\/(\d+)/);
  if (_cm) CHROME_MAJOR = parseInt(_cm[1], 10);
} catch (e) { /* navigator.userAgent unavailable in this context */ }

// Our OWN version, reported on every poll. The server compares it against
// the version it would serve in a fresh zip, which is what lets the panel
// tell "installed and healthy" from "installed but outdated" — and, when a
// poll dies at the bridge gate, "installed but locked out" from "never
// installed" (the stranded-fleet fix, 2026-08-04). A side-loaded extension
// has no STORE update channel, so this telemetry is how the panel points a
// stale install at its cure — and _maybeReloadForSelfUpdate below is what
// makes that cure land without a chrome://extensions visit.
let EXT_VERSION = '';
try { EXT_VERSION = (chrome.runtime.getManifest() || {}).version || ''; } catch (e) { /* */ }

/** Capture the transport identity once; an accepted command keeps this scope. */
function bridgeConnection() {
  return Object.freeze({serverUrl: SERVER_URL, clientId: CLIENT_ID, profile: PROFILE_NAME,
    headers: Object.freeze(buildHeaders())});
}

const bridgeOutbox = new BrowserResultOutbox({
  sessionStorage: typeof chrome !== 'undefined' && chrome.storage ? chrome.storage.session : null,
});
const bridgeCommands = new BrowserCommandExecutor({
  outbox: bridgeOutbox,
  createResources: () => _createTemporaryTabScope(),
  execute: (command, resources, connection) => executeCommand(
    command.type, command.params || {}, resources, connection),
  timeout: type => COMMAND_TIMEOUT_OVERRIDES[type] || COMMAND_TIMEOUT,
  withTimeout: (...args) => withTimeout(...args),
  now: () => Date.now(),
  describeError: error => _textForDiagnostic(error),
  settled: connection => bridgeTransport.nudge(connection),
  log: message => console.log(`[Bridge] ${message}`),
  warn: message => console.warn(`[Bridge] ${message}`),
  error: message => console.error(`[Bridge] ${message}`),
});
const bridgeTransport = new BrowserPollTransport({
  outbox: bridgeOutbox,
  connection: bridgeConnection,
  frame: connection => ({clientId: connection.clientId, chromeMajor: CHROME_MAJOR,
    extVersion: EXT_VERSION, protocolVersion: PROTOCOL_VERSION,
    capabilities: BROWSER_CAPABILITIES, profile: connection.profile}),
  fetch: (...args) => fetch(...args),
  setTimeout: (...args) => setTimeout(...args),
  clearTimeout: timer => clearTimeout(timer),
  badge: state => updateBadge(state),
  log: message => console.log(`[Bridge] ${message}`),
  warn: message => console.warn(`[Bridge] ${message}`),
  repair: connection => attemptAutoRepair({serverUrl: connection.serverUrl}),
  dispatch: (command, connection) => executeAndReport(command, connection),
  WebSocket: typeof WebSocket === 'function' ? WebSocket : null,
}, {
  fetchTimeout: FETCH_TIMEOUT, interval: POLL_INTERVAL, retryDelay: POLL_RETRY_DELAY,
  authRetryBase: AUTH_RETRY_BASE_DELAY, authRetryMax: AUTH_RETRY_MAX_DELAY,
  authGiveUpAfter: AUTH_GIVE_UP_AFTER, upgradeRetryDelay: UPGRADE_RETRY_DELAY,
  protocolVersion: PROTOCOL_VERSION, wsEnabled: true,
});

// Response-body capture is deliberately bounded.  The payload is transient
// reconstructible transport data: at most 1 MiB per capture, 384 KiB per
// response, 80 metadata rows, and 12 recently navigated tabs.
const NETWORK_CAPTURE_MAX_ENTRIES = 80;
const NETWORK_CAPTURE_MAX_TRACKED_REQUESTS = 160;
const NETWORK_CAPTURE_MAX_BODY_CHARS = 384 * 1024;
const NETWORK_CAPTURE_MAX_TOTAL_BODY_CHARS = 1024 * 1024;
const NETWORK_CAPTURE_HINT_RESERVE_CHARS = 256 * 1024;
const NETWORK_CAPTURE_RECENT_TABS = 12;
const NETWORK_CAPTURE_MAX_WEBSOCKET_FRAMES = 40;
// Captures are normally released by their owning command's finally or by the
// tab-close sweep. A command that wedges mid-flight (e.g. a hung CDP detach)
// would otherwise retain its resources forever — the keep-alive alarm keeps this
// service worker alive indefinitely, so the map never resets on its own.
const NETWORK_CAPTURE_REAP_IDLE_MS = 5 * 60 * 1000;
const NETWORK_CAPTURE_REAP_MAX_AGE_MS = 15 * 60 * 1000;
const NETWORK_CAPTURE_SETTLE_MAX_MS = 4500;
const NETWORK_CAPTURE_IDLE_MS = 650;
const _networkCaptures = new Map(); // captureId -> owned transient capture
const _networkCaptureByTab = new Map(); // tabId -> automatic body-capture id
const _recentNetworkByTab = new Map(); // tabId -> bounded public snapshot
let _networkListenerInstalled = false;

// One extension-owned CDP attachment per tab. Network capture, screenshots,
// trusted input and DevTools commands take independent leases on this broker;
// the last lease detaches. This prevents a screenshot from tearing down an
// active console/network session and prevents two simultaneous attach calls
// from racing each other.
const _cdpSessions = new Map(); // tabId -> {target, holders, attachPromise, tail}
let _cdpLeaseSequence = 0;
const CDP_SETTLE_TIMEOUT_MS = 5000;

// Console/debugger state is transient and explicitly bounded. It is useful
// only while diagnosing the page and is never written to extension storage.
const DEVTOOLS_MAX_LOG_ENTRIES = 200;
const DEVTOOLS_MAX_LOG_CHARS = 256 * 1024;
const DEVTOOLS_MAX_CONTEXTS = 80;
const DEVTOOLS_MAX_SCRIPTS = 120;
const DEVTOOLS_MAX_OBJECT_NODES = 400;
const DEVTOOLS_MAX_OBJECT_CHARS = 60 * 1024;
const DEVTOOLS_DEBUG_TTL_MS = 120000;
const DEVTOOLS_PAUSE_FAILSAFE_MS = 30000;
const DEVTOOLS_RECENT_TABS = 12;
const _devtoolsObservers = new Map(); // observerId -> bounded temporary sink
const _debugSessions = new Map(); // tabId -> persistent bounded debug session
const _recentDevtoolsByTab = new Map(); // tabId -> last bounded console snapshot

// MV3 event listeners are registered synchronously so Chrome can wake the
// service worker for debugger/tab lifecycle events.
chrome.debugger.onEvent.addListener(_onNetworkDebuggerEvent);
chrome.debugger.onEvent.addListener(_onDevtoolsDebuggerEvent);
chrome.debugger.onDetach.addListener(_onNetworkDebuggerDetach);
chrome.debugger.onDetach.addListener(_onCdpDebuggerDetach);
function _invalidateRecentNetworkOnUncapturedNavigation(details) {
  if (!details || Number(details.frameId) !== 0) return;
  const tabId = Number(details.tabId);
  if (!_networkCaptureByTab.has(tabId)) _recentNetworkByTab.delete(tabId);
}
chrome.webNavigation.onCommitted.addListener(
  _invalidateRecentNetworkOnUncapturedNavigation);
chrome.webNavigation.onHistoryStateUpdated.addListener(
  _invalidateRecentNetworkOnUncapturedNavigation);
chrome.webNavigation.onReferenceFragmentUpdated.addListener(
  _invalidateRecentNetworkOnUncapturedNavigation);
if (chrome.tabs && chrome.tabs.onCreated && typeof chrome.tabs.onCreated.addListener === 'function') {
  chrome.tabs.onCreated.addListener((tab) => {
    if (!tab || !Number.isInteger(tab.id) || tab.id <= 0) return;
    const openerId = Number(tab.openerTabId);
    if (!Number.isInteger(openerId) || openerId <= 0) return;
    if (_isOwnServerTab(tab)) return;
    _restoreAutomationTabs().then(() => {
      if (_automationTabIds.has(openerId) && !_temporaryTabIds.has(tab.id)) {
        _rememberAutomationTab(tab.id);
      }
    }).catch(() => {});
  });
}
chrome.tabs.onRemoved.addListener((tabId) => {
  _recentNetworkByTab.delete(Number(tabId));
  _recentDevtoolsByTab.delete(Number(tabId));
  _forgetAutomationTab(tabId);
  _stopDebugSession(Number(tabId), 'tab-closed').catch(() => {});
  for (const capture of Array.from(_networkCaptures.values())) {
    if (capture.tabId === Number(tabId)) {
      _stopNetworkCaptureInternal(
        capture.captureId, { remember: false }).catch(() => {});
    }
  }
});

// Self-update watchdog: Chrome re-reads an unpacked install folder on
// chrome.runtime.reload(), so once a freshly downloaded ZIP is unzipped
// OVER the loaded folder, the next keepAlive tick sees the on-disk manifest
// version differ from the running one and reloads — no extensions-page
// visit, no reload click. This also un-parks the 401/426 backoff states,
// whose own retry cadence is minutes. The cache-buster forces Chrome to
// serve the on-disk bytes rather than any install-time cache; a torn read
// mid-unzip throws and simply retries next tick.
async function _maybeReloadForSelfUpdate() {
  if (!EXT_VERSION) return;
  try {
    const resp = await fetch(
      chrome.runtime.getURL('manifest.json') + '?_selfUpdate=' + Date.now(),
      { cache: 'no-store' });
    if (!resp || !resp.ok) return;
    const diskVersion = String(
      ((await resp.json()) || {}).version || '').trim();
    if (!diskVersion || diskVersion === EXT_VERSION) return;
    // Queued results and executing commands live only in this worker's
    // memory — defer one tick rather than drop them on the floor.
    if (bridgeOutbox.size > 0 || bridgeCommands.status().inflight > 0) return;
    console.warn(`[Bridge] Extension files updated on disk ` +
                 `(v${EXT_VERSION} → v${diskVersion}); reloading`);
    chrome.runtime.reload();
  } catch (e) { /* torn read mid-unzip — the next keepAlive tick retries */ }
}

// ══════════════════════════════════════════
//  Lifecycle
// ══════════════════════════════════════════

chrome.runtime.onInstalled.addListener(() => {
  console.log('[Bridge] onInstalled');
  init();
});

chrome.runtime.onStartup.addListener(() => {
  console.log('[Bridge] onStartup');
  init();
});

// Keep-alive: restart poll if Service Worker was killed and restarted.
// Register idempotently respecting Chrome MV3's >= 0.5 min alarm contract.
(function ensureKeepAliveAlarm() {
  if (!chrome.alarms || typeof chrome.alarms.create !== 'function') return;
  const createAlarm = () => {
    try { chrome.alarms.create('keepAlive', { periodInMinutes: 0.5 }); } catch (_) {}
  };
  if (typeof chrome.alarms.get === 'function') {
    try {
      const maybePromise = chrome.alarms.get('keepAlive', (existing) => {
        if (!existing) createAlarm();
      });
      if (maybePromise && typeof maybePromise.then === 'function') {
        maybePromise.then((existing) => { if (!existing) createAlarm(); }).catch(() => {});
      }
      return;
    } catch (_) {}
  }
  createAlarm();
})();

chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name !== 'keepAlive') return;
  _reapIdleNetworkCaptures();
  _maybeReloadForSelfUpdate();
  if (!bridgeTransport.isRunning() && SERVER_URL) {
    console.log('[Bridge] Alarm keepAlive: restarting poll loop');
    startPolling();
  }
});

// Zero-input pairing: a zip downloaded from the server carries
// bridge_preseed.json with a freshly-minted agents:bridge key + the server
// URL the browser used to reach it. Adopt it ONLY into empty slots — a
// user-configured value always wins, so re-downloading never clobbers a
// working setup. An absent file (dev-loaded from the repo) is normal: skip.
function adoptBridgePreseed(storageData, generation) {
  const storedServerNorm = typeof storageData.serverUrl === 'string' && storageData.serverUrl
    ? normalizeTofuServerUrl(storageData.serverUrl, { baseUrl: storageData.serverUrl })
    : { ok: false };
  const storedOrigin = storedServerNorm.ok ? _serverOriginKey(storedServerNorm.url) : '';
  const hasStoredSecret = !!(storageData.bridgeSecret || (storedOrigin && BRIDGE_SECRETS_BY_ORIGIN[storedOrigin]));
  if (hasStoredSecret && storageData.serverUrl) {
    return Promise.resolve();
  }
  return fetch(chrome.runtime.getURL('bridge_preseed.json'))
    .then((r) => (r && r.ok ? r.json() : null))
    .then(async (pre) => {
      if (generation !== serverConfigurationGeneration || !pre || typeof pre !== 'object') return;
      const preSecret = typeof pre.bridgeSecret === 'string' ? pre.bridgeSecret.trim() : '';
      const preServerRaw = typeof pre.serverUrl === 'string' ? pre.serverUrl : '';
      if (!storageData.serverUrl && preServerRaw) {
        // Resolve the raw address before storing or logging anything about it.
        // Passing it intact also preserves the missing-scheme probe fallback.
        const result = await configureServer(preServerRaw, preServerRaw, generation);
        if (result && result.ok && generation === serverConfigurationGeneration) {
          const resolvedOrigin = _serverOriginKey(result.url);
          if (!hasStoredSecret && preSecret && resolvedOrigin && !BRIDGE_SECRETS_BY_ORIGIN[resolvedOrigin]) {
            console.log('[Bridge] Adopting pre-paired bridge secret from the downloaded package');
            setBridgeSecret(preSecret, resolvedOrigin);
          }
          return true;
        }
        return false;
      }
      if (!hasStoredSecret && preSecret && storedOrigin) {
        const preNorm = preServerRaw
          ? normalizeTofuServerUrl(preServerRaw, { baseUrl: preServerRaw })
          : { ok: false };
        const preOrigin = preNorm.ok ? _serverOriginKey(preNorm.url) : '';
        // Only apply a preseed secret to an already-configured server if its
        // origin matches — never send Server A's preseed key to Server B.
        if (!preOrigin || preOrigin === storedOrigin) {
          console.log('[Bridge] Adopting pre-paired bridge secret from the downloaded package');
          setBridgeSecret(preSecret, storedOrigin);
        }
      }
    })
    .catch(() => { /* no preseed in this package — manual pairing still works */ });
}

let _initInFlight = null;

function init() {
  if (_initInFlight) return _initInFlight;
  const generation = ++serverConfigurationGeneration;
  _reapOrphanedRepairTab();
  _recoverTemporaryTabs().catch((error) => {
    console.warn('[TemporaryTabs] recovery failed:', _textForDiagnostic(error));
  });
  _restoreAutomationTabs();
  const outboxRestore = bridgeOutbox.restore();
  // Generate or restore a stable client ID for per-device command routing.
  // Then adopt the download-time preseed (if any) BEFORE server detection,
  // so a freshly-installed package pairs with zero user input.
  // v4 base keys: ['clientId', 'bridgeSecret', 'serverUrl']; profileName is
  // optional v5 identity metadata and never changes preseed adoption.
  let resolveInit;
  _initInFlight = new Promise((resolve) => { resolveInit = resolve; });
  const completeInit = () => {
    _initInFlight = null;
    if (resolveInit) resolveInit();
  };
  chrome.storage.local.get(['clientId', 'bridgeSecret', 'serverUrl', 'profileName'], (data) => {
    data = data || {};
    if (data.clientId) {
      CLIENT_ID = data.clientId;
    } else {
      CLIENT_ID = CLIENT_ID || crypto.randomUUID();
      chrome.storage.local.set({ clientId: CLIENT_ID });
    }
    PROFILE_NAME = data.profileName || '';
    const finishInit = (extra) => {
      const ext = extra && typeof extra === 'object' ? extra : {};
      BRIDGE_SECRETS_BY_ORIGIN = _normalizeBridgeSecretsByOrigin(ext.bridgeSecretsByOrigin);
      SAVED_SERVERS = _normalizeSavedServers(ext.savedServers);
      const legacySecret = typeof data.bridgeSecret === 'string' ? data.bridgeSecret.trim() : '';
      const storedServerNorm = typeof data.serverUrl === 'string'
        ? normalizeTofuServerUrl(data.serverUrl, { baseUrl: data.serverUrl })
        : { ok: false };
      const storedOrigin = storedServerNorm.ok ? _serverOriginKey(storedServerNorm.url) : '';
      const activeOrigin = _serverOriginKey(SERVER_URL) || storedOrigin;
      if (legacySecret && activeOrigin && !BRIDGE_SECRETS_BY_ORIGIN[activeOrigin]) {
        // Migrate legacy flat bridgeSecret onto the active serverUrl origin.
        BRIDGE_SECRETS_BY_ORIGIN[activeOrigin] = legacySecret;
        try {
          chrome.storage.local.set({ bridgeSecretsByOrigin: { ...BRIDGE_SECRETS_BY_ORIGIN } });
        } catch (_) {}
      }
      if (activeOrigin) {
        BRIDGE_SECRET = BRIDGE_SECRETS_BY_ORIGIN[activeOrigin] || '';
      } else {
        BRIDGE_SECRET = legacySecret;
      }
      if (storedServerNorm.ok && !SAVED_SERVERS.includes(storedServerNorm.url)) {
        _rememberSavedServer(storedServerNorm.url, false);
      }
      // Wait for outbox restoration from chrome.storage.session before polling
      // so cold-wake empty polls can never wipe pre-crash receipts.
      Promise.resolve(outboxRestore).catch(() => 0).then(() => {
        identityHydrated = true;
        completeInit();
        if (pollingAfterIdentity) startPolling();
        console.log('[Bridge] Client ID:', CLIENT_ID,
                    BRIDGE_SECRET ? '(bridge secret configured)' : '');
        if (generation !== serverConfigurationGeneration) return;
        if (data.serverUrl !== undefined && typeof data.serverUrl !== 'string') {
          console.warn('[Bridge] Stored server address rejected: expected a string.');
          return;
        }
        adoptBridgePreseed(data, generation).then(adopted => {
          if (!adopted && generation === serverConfigurationGeneration) autoDetectServer(generation);
        });
      });
    };
    chrome.storage.local.get(['bridgeSecretsByOrigin', 'savedServers'], finishInit);
  });
  return _initInFlight;
}

function setBridgeSecret(secret, originOverride) {
  const trimmed = typeof secret === 'string' ? secret.trim() : '';
  const targetOrigin = originOverride !== undefined
    ? _serverOriginKey(originOverride)
    : _serverOriginKey(SERVER_URL);
  if (targetOrigin) {
    if (trimmed) {
      BRIDGE_SECRETS_BY_ORIGIN[targetOrigin] = trimmed;
    } else {
      delete BRIDGE_SECRETS_BY_ORIGIN[targetOrigin];
    }
  }
  const currentOrigin = _serverOriginKey(SERVER_URL);
  if (!targetOrigin || targetOrigin === currentOrigin) {
    BRIDGE_SECRET = trimmed;
  }
  try {
    chrome.storage.local.set({
      bridgeSecret: BRIDGE_SECRET,
      bridgeSecretsByOrigin: { ...BRIDGE_SECRETS_BY_ORIGIN },
    });
  } catch (_) {}
  console.log('[Bridge] Bridge secret', BRIDGE_SECRET ? 'set' : 'cleared');
  // The user may have just fixed a wrong secret: drop the backoff and cancel
  // a parked 5-minute probe so the new credentials are tried NOW.
  if (!targetOrigin || targetOrigin === currentOrigin) {
    void bridgeTransport.reconnect();
  }
}

function buildHeaders() {
  const h = { 'Content-Type': 'application/json', 'Accept': 'application/json' };
  if (BRIDGE_SECRET) h['X-Bridge-Secret'] = BRIDGE_SECRET;
  return h;
}

// ══════════════════════════════════════════
//  Server Detection
// ══════════════════════════════════════════

let serverConfigurationGeneration = 0;
let serverConfigurationCommit = Promise.resolve();

function autoDetectServer(generation = ++serverConfigurationGeneration) {
  if (generation !== serverConfigurationGeneration) return;
  chrome.storage.local.get(['serverUrl'], (data) => {
    if (generation !== serverConfigurationGeneration) return;
    if (data.serverUrl !== undefined && typeof data.serverUrl !== 'string') {
      console.warn('[Bridge] Stored server address rejected: expected a string.');
      return;
    }
    if (data.serverUrl) {
      // Stored values predate normalization (a raw "…/#/chat" paste) or come
      // from a preseed: resolve them like a fresh entry.
      void configureServer(data.serverUrl, data.serverUrl, generation, true);
      return;
    }
    // Scan open tabs for a Tofu page; its address-bar URL is resolved to
    // the real base, reverse-proxy prefix included.
    chrome.tabs.query({}, (tabs) => {
      if (generation !== serverConfigurationGeneration) return;
      const tab = tabs.find(t => t.title && t.title.includes('Tofu') && t.url
                                 && normalizeTofuServerUrl(t.url).ok);
      if (tab) void configureServer(tab.url, SERVER_URL, generation);
    });
  });
}

/* Resolve any user/stored/detected address and adopt it. Returns the
 * resolver verdict ({ok, url, verified, warning} or {ok:false, error}). */
async function configureServer(input, baseUrl = SERVER_URL, generation, restoring = false) {
  const normalized = normalizeTofuServerUrl(input, {baseUrl});
  if (!normalized.ok) {
    console.warn('[Bridge] Server address rejected:', normalized.error);
    return normalized;
  }
  if (generation === undefined) generation = ++serverConfigurationGeneration;
  if (generation !== serverConfigurationGeneration) {
    return {ok: false, error: 'Server configuration was superseded by a newer choice.'};
  }
  const resolved = await resolveTofuServerUrl(input, {
    fetch: (...args) => fetch(...args), timeoutMs: FETCH_TIMEOUT, baseUrl});
  if (generation !== serverConfigurationGeneration) {
    return {ok: false, error: 'Server configuration was superseded by a newer choice.'};
  }
  if (!resolved.ok) {
    console.warn('[Bridge] Server address rejected:', resolved.error);
    return resolved;
  }
  const commit = serverConfigurationCommit.then(async () => {
    if (generation !== serverConfigurationGeneration) {
      return {ok: false, error: 'Server configuration was superseded by a newer choice.'};
    }
    let previous;
    try {
      previous = await chrome.storage.local.get(['serverUrl']);
    } catch (_) {
      if (!SERVER_URL && generation === serverConfigurationGeneration) autoDetectServer(generation);
      return {ok: false, error: 'Could not read the saved server address. The previous selection is unchanged; try saving again.'};
    }
    if (generation !== serverConfigurationGeneration) {
      return {ok: false, error: 'Server configuration was superseded by a newer choice.'};
    }
    if (!(restoring && previous.serverUrl === resolved.url)) {
      try {
        await chrome.storage.local.set({serverUrl: resolved.url});
      } catch (_) {
        if (restoring && generation === serverConfigurationGeneration) {
          setServer(resolved.url);
          return {...resolved, warning: 'Connected using the stored address; its normalized form could not be saved.'};
        }
        if (!SERVER_URL && generation === serverConfigurationGeneration) autoDetectServer(generation);
        return {ok: false, error: 'Could not save the server address. The previous stored selection is retained.'};
      }
    }
    setServer(resolved.url);
    return resolved;
  });
  serverConfigurationCommit = commit.then(() => {}, () => {});
  return commit;
}

function setServer(input) {
  const normalized = normalizeTofuServerUrl(input, {baseUrl: input});
  if (!normalized.ok) return;
  const url = normalized.url;
  if (url === SERVER_URL) return;
  const prevOrigin = _serverOriginKey(SERVER_URL);
  const nextOrigin = _serverOriginKey(url);
  SERVER_URL = url;
  if (prevOrigin !== nextOrigin) {
    // Isolate bridge secrets by server origin: never carry Server A's
    // X-Bridge-Secret over to Server B.
    const scopedSecret = (nextOrigin && BRIDGE_SECRETS_BY_ORIGIN[nextOrigin]) || '';
    const changed = BRIDGE_SECRET !== scopedSecret;
    BRIDGE_SECRET = scopedSecret;
    if (changed || prevOrigin) {
      try {
        chrome.storage.local.set({ bridgeSecret: BRIDGE_SECRET });
      } catch (_) {}
    }
  }
  _rememberSavedServer(url, true);
  console.log('[Bridge] Server:', SERVER_URL);
  registerOriginMarker(url);
  bridgeTransport.resetAuthentication();
  stopPolling();
  startPolling();
}

/* The web app pins browser automation to THIS machine by reading the DOM
 * stamp left by origin_marker.js — without it the server sees an anonymous
 * fleet of polling devices (two computers, one account) and any can win a
 * given call. Registration must be dynamic: the paired origin + mount path
 * prefix is only known at runtime. In MV3, registerContentScripts rejects
 * with "Duplicate script ID" when updating an existing registration, so we
 * update in place (or unregister first) whenever the user switches servers. */
async function registerOriginMarker(serverUrl) {
  if (!chrome.scripting || !chrome.scripting.registerContentScripts) return;
  const match = originMarkerMatchPattern(serverUrl);
  if (!match) return;
  const script = {
    id: 'tofu-origin-marker',
    js: ['origin_marker.js'],
    matches: [match],
    runAt: 'document_start',
  };
  try {
    let existing = [];
    if (typeof chrome.scripting.getRegisteredContentScripts === 'function') {
      existing = await chrome.scripting.getRegisteredContentScripts({ ids: ['tofu-origin-marker'] });
    }
    if (Array.isArray(existing) && existing.length > 0) {
      if (typeof chrome.scripting.updateContentScripts === 'function') {
        await chrome.scripting.updateContentScripts([script]);
        return;
      }
      if (typeof chrome.scripting.unregisterContentScripts === 'function') {
        await chrome.scripting.unregisterContentScripts({ ids: ['tofu-origin-marker'] });
      }
    }
    await chrome.scripting.registerContentScripts([script]);
  } catch (e) {
    if (typeof chrome.scripting.updateContentScripts === 'function') {
      try {
        await chrome.scripting.updateContentScripts([script]);
        return;
      } catch (_) {}
    }
    console.warn('[Bridge] origin marker registration failed:', e);
  }
}

// ══════════════════════════════════════════
//  Auto re-pair — ZERO user input (owner decree 2026-08-04)
// ══════════════════════════════════════════
//
// The credential this bridge needs is an agents:bridge key, and minting one
// requires the user's OWN authenticated Tofu session — which this browser
// already has whenever a Tofu tab is open. So a stale key heals itself:
// run the panel's OWN mint call in the Tofu tab's page context and adopt
// what comes back. The user never sees a secret, never pastes anything,
// never opens a tunnel by hand.

/* Runs INSIDE the Tofu app tab (MAIN world). Uses the page's own API
 * client, so whatever auth the app carries (cookie session / SSO /
 * bearer) applies exactly as it does for the panel's mint button.
 * Returns {token} or {error}. */
function _tofuMintBridgeKey(expectedServerUrl) {
  try {
    // This function is serialized into the page. Recheck the live location:
    // the tab can navigate after the worker selected it for pairing.
    const server = new URL(expectedServerUrl);
    const page = new URL(window.location.href);
    const base = server.pathname.replace(/\/+$/, '');
    if (!['http:', 'https:'].includes(server.protocol) || page.origin !== server.origin
        || !(page.pathname === base || page.pathname.startsWith(base + '/'))) {
      return Promise.resolve({error: 'wrong-tofu-server'});
    }
    const api = window.Api;
    if (!api || !api.desktop || typeof api.desktop.mintToken !== 'function') {
      return Promise.resolve({ error: 'tofu-api-unavailable' });
    }
    return Promise.resolve(api.desktop.mintToken('browser-ext-autorepair'))
      .then((r) => ((r && r.token) ? { token: r.token } : { error: 'mint-refused' }))
      .catch((e) => ({ error: String(e) }));
  } catch (e) {
    return Promise.resolve({ error: String(e) });
  }
}

async function _mintKeyViaTab(tabId, serverUrl = SERVER_URL) {
  const previousSecret = BRIDGE_SECRET;
  if (serverUrl !== SERVER_URL) return false;
  const results = await chrome.scripting.executeScript({
    target: { tabId },
    world: 'MAIN',
    func: _tofuMintBridgeKey,
    args: [serverUrl],
  });
  if (serverUrl !== SERVER_URL || previousSecret !== BRIDGE_SECRET) return false;
  const r = results && results[0] && results[0].result;
  if (r && r.token) {
    console.log('[Bridge] Auto re-pair: fresh bridge key minted via a Tofu tab');
    setBridgeSecret(r.token, serverUrl);   // resets the auth backoff + polls immediately
    return true;
  }
  console.warn('[Bridge] Auto re-pair: mint via tab failed:', r && r.error);
  return false;
}

/* The repair ladder. Silent by design; the only visible surface is the
 * popup's repair row, whose button calls this with {forceTab:true}.
 *
 *   1. An already-open Tofu tab on OUR server → mint in its page context.
 *      Invisible, costs nothing, safe to run on every backed-off 401.
 *   2. No Tofu tab → open one ourselves (hidden in the background; a
 *      FOREGROUND tab only from the popup button's user gesture), mint,
 *      close it. Cooldown-bound so a permanently-dead server never flashes
 *      a tab every 5 minutes. A tab that lands on an SSO login wall fails
 *      the mint and is closed (hidden) or left open (foreground — the user
 *      signs in there and the next ladder run completes the re-pair). */
// A tab hosting the Tofu client itself. Own-server tabs are never
// navigation targets (replacing one would yank the chat out from under the
// user) and never working-tab candidates — the server skips the isClient
// rows cmdListTabs flags.
function _isOwnServerTab(tab, serverUrl = SERVER_URL) {
  if (!tab?.url || !serverUrl) return false;
  try {
    const server = new URL(serverUrl);
    const page = new URL(tab.url);
    const base = server.pathname.replace(/\/+$/, '');
    return ['http:', 'https:'].includes(server.protocol) && page.origin === server.origin
      && (page.pathname === base || page.pathname.startsWith(base + '/'));
  } catch (_) { return false; }
}

/* Worker-restart reconciliation for the hidden repair tab. init() runs on
 * every service-worker (re)start, so a ladder that died mid-flight gets its
 * recorded tab reaped here — unless it became a usable Tofu page (kept: the
 * next ladder rung mints from it invisibly) or the user navigated it away
 * (hands off). */
async function _reapOrphanedRepairTab() {
  let tabId = null;
  try {
    const data = await chrome.storage.session.get(REPAIR_TAB_SESSION_KEY);
    tabId = data ? data[REPAIR_TAB_SESSION_KEY] : null;
  } catch (_) { return; }
  if (tabId == null) return;
  try { await chrome.storage.session.remove(REPAIR_TAB_SESSION_KEY); } catch (_) {}
  let tab = null;
  try { tab = await chrome.tabs.get(tabId); } catch (_) { return; }
  if (!tab) return;
  // init() has not restored the module-level SERVER_URL yet — read the
  // paired origin from storage so the own-server check holds on a restart.
  let serverUrl = '';
  try {
    const cfg = await chrome.storage.local.get(['serverUrl']);
    const normalized = normalizeTofuServerUrl(cfg && cfg.serverUrl, {baseUrl: cfg && cfg.serverUrl});
    serverUrl = normalized.ok ? normalized.url : '';
  } catch (_) {}
  const url = String(tab.url || '');
  const isOwn = _isOwnServerTab(tab, serverUrl);
  if (isOwn && tab.status === 'complete') return;
  const stillOurs = !url || url.startsWith('about:') ||
    url.startsWith('chrome-error:') || isOwn;
  if (!stillOurs) return;
  try { await chrome.tabs.remove(tabId); } catch (_) {}
}

async function attemptAutoRepair(opts) {
  opts = opts || {};
  const serverUrl = opts.serverUrl || SERVER_URL;
  const previousSecret = BRIDGE_SECRET;
  const stillCurrent = () => serverUrl === SERVER_URL && previousSecret === BRIDGE_SECRET;
  if (_repairInFlight || !serverUrl || !stillCurrent()) return false;
  _repairInFlight = true;
  try {
    let tabs = [];
    try { tabs = await chrome.tabs.query({}); } catch (e) { /* tabs unavailable */ }
    if (!stillCurrent()) return false;
    const mine = tabs.filter((t) => t.id != null && _isOwnServerTab(t));
    for (const t of mine) {
      try {
        if (await _mintKeyViaTab(t.id, serverUrl)) return true;
      } catch (e) {
        console.warn('[Bridge] Auto re-pair: tab', t.id,
                     'not usable:', e && e.message);
      }
      if (!stillCurrent()) return false;
    }
    // A Tofu tab exists but refused the mint — opening another copy changes
    // nothing; the next backed-off probe retries this same ladder.
    if (mine.length) return false;
    const now = Date.now();
    if (!opts.forceTab && now - _lastRepairTabAt < REPAIR_TAB_COOLDOWN) {
      return false;
    }
    let tab = null;
    try {
      tab = await chrome.tabs.create({ url: serverUrl,
                                       active: !!opts.forceTab });
    } catch (e) {
      console.warn('[Bridge] Auto re-pair: could not open a Tofu tab:',
                   e && e.message);
      return false;
    }
    _lastRepairTabAt = now;
    if (!opts.forceTab) {
      // Ledger for _reapOrphanedRepairTab: written before the first await
      // that can outlive the worker — a kill mid-wait is the leak.
      try {
        await chrome.storage.session.set(
          { [REPAIR_TAB_SESSION_KEY]: tab.id });
      } catch (_) {}
    }
    try {
      await waitForTabLoad(tab.id, 20000);
      const ok = stillCurrent()
        && await _mintKeyViaTab(tab.id, serverUrl).catch(() => false);
      if (ok || !opts.forceTab) {
        try { await chrome.tabs.remove(tab.id); } catch (_) {}
      }
      // Foreground + failed: leave the tab open — the user completes the
      // sign-in there, and the next ladder run finishes the re-pair.
      return ok;
    } catch (e) {
      if (!opts.forceTab) {
        try { await chrome.tabs.remove(tab.id); } catch (_) {}
      }
      return false;
    }
  } finally {
    _repairInFlight = false;
    try { await chrome.storage.session.remove(REPAIR_TAB_SESSION_KEY); } catch (_) {}
  }
}
// ══════════════════════════════════════════
//  Polling — Single Endpoint
// ══════════════════════════════════════════

// Transport owns scheduling; command execution owns settlement and resources.
function startPolling() {
  if (!identityHydrated) { pollingAfterIdentity = true; return; }
  pollingAfterIdentity = false;
  return bridgeTransport.start();
}
function stopPolling() { pollingAfterIdentity = false; bridgeTransport.stop(); }
function executeAndReport(command, connection = bridgeConnection()) {
  return bridgeCommands.execute(command, connection);
}

function _tofuError(message, phase = 'runtime', extra = {}) {
  const err = new Error(String(message || 'Browser command failed'));
  err.tofuPhase = phase;
  if (extra && extra.code) err.tofuCode = String(extra.code);
  if (extra && extra.stack) err.tofuStack = String(extra.stack);
  if (extra && extra.page && typeof extra.page === 'object') err.tofuPage = extra.page;
  return err;
}

function withTimeout(promise, ms, timeoutMsg) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(_tofuError(timeoutMsg, 'timeout', { code: 'extension_command_timeout' })),
      ms,
    );
    promise.then(
      (val) => { clearTimeout(timer); resolve(val); },
      (err) => { clearTimeout(timer); reject(err); },
    );
  });
}

// ══════════════════════════════════════════
//  Command Router & Centralized Pre-Execution Security Gate
// ══════════════════════════════════════════

const _TAB_READ_COMMANDS = new Set([
  'read_tab', 'screenshot_tab', 'get_interactive_elements', 'summarize_page',
  'get_app_state', 'page_state', 'page_snapshot', 'page_som_overlay',
  'form_inspect', 'resolve_download_url', 'devtools', 'network_capture_start',
]);

const _TAB_MUTATE_COMMANDS = new Set([
  'execute_js', 'page_execute', 'click_element', 'page_click',
  'set_checked', 'page_check', 'select_option', 'page_select',
  'hover_element', 'keyboard_input', 'page_press', 'type_text',
  'page_fill', 'page_drag', 'page_upload', 'page_dialog',
  'page_batch', 'scroll_page', 'wait_for_element', 'go_back', 'go_forward',
]);

const _AUTHORIZED_TAB_SYMBOL = Symbol('tofu.authorizedTab');

async function _enforceCommandSecurity(type, params) {
  const p = params && typeof params === 'object' ? params : {};
  const isRead = _TAB_READ_COMMANDS.has(type);
  const isMutate = _TAB_MUTATE_COMMANDS.has(type);

  if (isRead || isMutate) {
    if (p.tabId == null) {
      if (type === 'screenshot_tab') return null; // cmdScreenshotTab resolves active tab and validates it
      return null; // Let command throw its canonical missing-tabId error
    }
    let tab;
    try {
      tab = await chrome.tabs.get(Number(p.tabId));
    } catch (e) {
      throw _tofuError(`Tab ${p.tabId} not found: ${e.message}`, 'precheck', { code: 'tab_not_found' });
    }
    if (tab && tab.url && isProtectedUrl(tab.url)) {
      throw _tofuError(`Cannot access protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
    }
    if (isMutate && _isOwnServerTab(tab)) {
      throw _tofuError(
        `Cannot execute mutating command '${type}' on the Tofu client tab`,
        'precheck',
        { code: 'own_server_tab_protected' },
      );
    }
    await _assertExpectedDomain(p, tab);
    return tab;
  }

  if (type === 'navigate' || type === 'update_tab') {
    if (p.url != null && String(p.url).trim()) {
      const targetUrl = String(p.url).trim();
      if (!/^https?:\/\//i.test(targetUrl) || isProtectedUrl(targetUrl)) {
        throw _tofuError(`Cannot navigate to protected or non-HTTP(S) URL: ${_urlForDiagnostic(targetUrl)}`, 'precheck', { code: 'protected_url' });
      }
      if (isBinaryAssetUrl(targetUrl)) {
        throw _tofuError(`Refusing to navigate tab to binary asset URL: ${_urlForDiagnostic(targetUrl)}`, 'precheck', { code: 'binary_asset_url' });
      }
    }
    if (p.tabId != null) {
      const tab = await chrome.tabs.get(Number(p.tabId));
      if (type === 'update_tab' && p.url != null && _isOwnServerTab(tab)) {
        throw _tofuError('Cannot navigate the Tofu client tab via update_tab', 'precheck', { code: 'own_server_tab_protected' });
      }
      await _assertExpectedDomain(p, tab);
      return tab;
    }
    return null;
  }

  if (type === 'create_tab') {
    const requestedUrl = String(p.url || '').trim();
    if (requestedUrl && requestedUrl !== 'about:blank') {
      if (!/^https?:\/\//i.test(requestedUrl) || isProtectedUrl(requestedUrl)) {
        throw _tofuError(`Cannot open protected or non-HTTP(S) URL: ${_urlForDiagnostic(requestedUrl)}`, 'precheck', { code: 'protected_url' });
      }
    }
  }
  return null;
}

async function executeCommand(type, params, temporaryTabs, connection = bridgeConnection()) {
  const authorizedTab = await _enforceCommandSecurity(type, params);
  if (authorizedTab && params && typeof params === 'object') {
    params = Object.assign({}, params);
    params[_AUTHORIZED_TAB_SYMBOL] = authorizedTab;
  }
  switch (type) {
    case 'list_tabs':      return cmdListTabs(params);
    case 'read_tab':       return cmdReadTab(params);
    case 'execute_js':     return cmdExecuteJs(params);
    case 'screenshot_tab': return cmdScreenshotTab(params);
    case 'get_cookies':    return cmdGetCookies(params);
    case 'cookie_presence': return cmdCookiePresence(params);
    case 'set_cookie':     return cmdSetCookie(params);
    case 'remove_cookie':  return cmdRemoveCookie(params);
    case 'match_cookies':  return cmdMatchCookies(params);
    case 'get_history':    return cmdGetHistory(params);
    case 'get_bookmarks':  return cmdGetBookmarks(params);
    case 'create_tab':     return cmdCreateTab(params);
    case 'close_tab':      return cmdCloseTab(params);
    case 'update_tab':     return cmdUpdateTab(params);
    case 'navigate':       return cmdNavigate(params);
    case 'get_interactive_elements': return cmdGetInteractiveElements(params);
    case 'click_element':  return cmdClickElement(params);
    case 'set_checked':    return cmdSetChecked(params);
    case 'select_option':  return cmdSelectOption(params);
    case 'hover_element':  return cmdHoverElement(params);
    case 'keyboard_input': return cmdKeyboardInput(params);
    case 'type_text':      return cmdTypeText(params);
    case 'scroll_page':    return cmdScrollPage(params);
    case 'go_back':        return cmdGoBack(params);
    case 'go_forward':     return cmdGoForward(params);
    case 'wait_for_element': return cmdWaitForElement(params);
    case 'summarize_page': return cmdSummarizePage(params);
    case 'get_app_state':  return cmdGetAppState(params);
    case 'download':       return cmdDownload(params, connection);
    case 'download_url':   return cmdDownloadUrl(params);
    case 'resolve_download_url': return cmdResolveDownloadUrl(params);
    case 'site_capability': return cmdSiteCapability(params, temporaryTabs, connection);
    case 'notify':         return cmdNotify(params);
    case 'fetch_url':      return cmdFetchUrl(params, temporaryTabs, connection);
    case 'fetch_file_to_server': return cmdFetchFileToServer(params, connection);
    case 'research_url':   return cmdResearchUrl(params, temporaryTabs);
    case 'devtools':       return cmdDevtools(params);
    case 'page_state':     return cmdPageState(params);
    case 'page_snapshot':  return cmdPageSnapshot(params);
    case 'page_som_overlay': return cmdPageSomOverlay(params);
    case 'page_click':     return cmdPageClick(params);
    case 'page_check':     return cmdPageCheck(params);
    case 'page_drag':      return cmdPageDrag(params);
    case 'page_fill':      return cmdPageFill(params);
    case 'page_press':     return cmdPagePress(params);
    case 'page_select':    return cmdPageSelect(params);
    case 'page_execute':   return cmdPageExecute(params);
    case 'page_upload':    return cmdPageUpload(params);
    case 'page_batch':     return cmdPageBatch(params);
    case 'form_inspect':   return cmdFormInspect(params);
    case 'page_dialog':    return cmdPageDialog(params);
    case 'network_capture_start': return cmdNetworkCaptureStart(params);
    case 'network_capture_stop': return cmdNetworkCaptureStop(params);
    case 'wait_download':  return cmdWaitDownload(params, connection);
    default:
      throw _tofuError(`Unknown command: ${type}`, 'precheck', { code: 'unknown_command' });
  }
}

// ══════════════════════════════════════════
//  Tab Commands
// ══════════════════════════════════════════

async function cmdListTabs(params) {
  await _restoreAutomationTabs();
  const queryOpts = {};
  if (params.active !== undefined) queryOpts.active = params.active;
  if (params.currentWindow !== undefined) queryOpts.currentWindow = params.currentWindow;
  if (params.url) queryOpts.url = params.url;

  const tabs = await chrome.tabs.query(queryOpts);
  if (Object.keys(queryOpts).length === 0 && tabs.length > 0 && _automationTabIds.size > 0) {
    const openIds = new Set(tabs.map(t => Number(t.id)));
    let pruned = false;
    for (const id of [..._automationTabIds]) {
      if (!openIds.has(id)) {
        _automationTabIds.delete(id);
        pruned = true;
      }
    }
    if (pruned) _persistAutomationTabs();
  }
  return tabs.map(t => ({
    id: t.id,
    title: t.title || '',
    url: t.url || '',
    active: t.active,
    windowId: t.windowId,
    index: t.index,
    status: t.status,
    pinned: t.pinned,
    isClient: _isOwnServerTab(t),
    automation: _automationTabIds.has(Number(t.id)),
  }));
}

async function cmdReadTab(params) {
  const tabId = params.tabId;
  const selector = params.selector || null;
  const maxChars = params.maxChars || 50000;

  if (tabId == null) throw new Error('No tabId specified');

  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch (e) {
    throw new Error(`Tab ${tabId} not found: ${e.message}`);
  }
  if (tab.url && isProtectedUrl(tab.url)) {
    throw new Error(`Cannot read protected page: ${tab.url}`);
  }
  await _assertExpectedDomain(params, tab);

  // Wait for tab to finish loading
  if (tab.status !== 'complete') {
    await waitForTabLoad(tabId, 10000);
  }

  const target = _pageTarget(params);
  const results = await chrome.scripting.executeScript({
    target,
    func: _extractContent,
    args: [selector, maxChars, 'read'],
  });

  if (results && results[0] && results[0].result) {
    const r = results[0].result;
    if (params.frameId != null && (!r.url || results.length !== 1 ||
        results[0].frameId !== Number(params.frameId) || results[0].documentId !== params.expectedDocumentId)) {
      throw new Error('Cannot verify target frame content document');
    }
    if (typeof r.title !== 'string') r.title = tab.title || '';
    if (!r.url) r.url = tab.url || '';
    const network = _recentNetworkByTab.get(Number(tabId));
    if (network && (params.frameId == null || Number(params.frameId) === 0)
        && network.pageUrl === r.url) {
      r.network = network;
    } else if (network && network.pageUrl !== (tab.url || '')) {
      // Never attach a prior document's API data to the current page. Manual
      // browser navigations normally invalidate through webNavigation; this
      // exact-URL check is the fail-closed backstop for event races.
      _recentNetworkByTab.delete(Number(tabId));
    }
    return r;
  }

  if (params.frameId != null) throw new Error('No content returned by the authorized frame document');
  return { text: '', title: tab.title || '', url: tab.url || '', error: 'No content extracted' };
}

function waitForTabLoad(tabId, maxWait = 10000) {
  return new Promise((resolve) => {
    const timeout = setTimeout(() => {
      chrome.tabs.onUpdated.removeListener(listener);
      resolve();
    }, maxWait);

    const listener = (updatedId, changeInfo) => {
      if (updatedId === tabId && changeInfo.status === 'complete') {
        clearTimeout(timeout);
        chrome.tabs.onUpdated.removeListener(listener);
        resolve();
      }
    };
    chrome.tabs.onUpdated.addListener(listener);

    chrome.tabs.get(tabId).then(t => {
      if (t.status === 'complete') {
        clearTimeout(timeout);
        chrome.tabs.onUpdated.removeListener(listener);
        resolve();
      }
    }).catch(() => {
      clearTimeout(timeout);
      chrome.tabs.onUpdated.removeListener(listener);
      resolve();
    });
  });
}

// Serialized as one function by Chrome. Keep both document projections in this realm.
function _extractContent(selector, maxChars, mode, expectedOrigin) {
  if (expectedOrigin && location.origin !== expectedOrigin) return {originMismatch: location.href};
  if (mode === 'rendered') return captureRenderedContent();

  const extracted = captureHtml();
  if (mode === 'read') {
    try {
      extracted.contentSnapshot = captureRenderedContent();
    } catch (_) { /* Optional enrichment must not break baseline HTML reads. */ }
  }
  return extracted;

  function captureHtml() {
    const source = {url: location.href, title: document.title || ''};
    if (selector) {
      const elements = document.querySelectorAll(selector);
      const results = [];
      elements.forEach((el, i) => {
        if (i >= 100) return;
        results.push({
          tag: el.tagName.toLowerCase(),
          text: el.innerText || el.textContent || '',
          html: el.innerHTML.substring(0, 500),
          attrs: Object.fromEntries(
            Array.from(el.attributes).slice(0, 10).map(a => [a.name, a.value.substring(0, 200)])
          ),
        });
      });
      return { ...source, elements: results, count: elements.length };
    }

    // Page HTML is the PRIMARY payload: the server runs trafilatura/BS4
    // extraction on it (same pipeline as fetch_page_content) and discards
    // innerText whenever extraction succeeds. Cap at 2MB to avoid message bloat.
    const MAX_HTML = 2 * 1024 * 1024;
    let html = document.documentElement ? document.documentElement.outerHTML : '';
    let htmlTruncated = false;
    if (html.length > MAX_HTML) {
      html = html.substring(0, MAX_HTML);
      htmlTruncated = true;
    }

    const meta = {};
    document.querySelectorAll('meta').forEach(m => {
      const name = m.getAttribute('name') || m.getAttribute('property');
      if (name) meta[name] = (m.getAttribute('content') || '').substring(0, 200);
    });

    // innerText is only a FALLBACK for when HTML is too small for the server to
    // extract from (server gates extraction on html.length > 200). read_tab waits
    // for load, so outerHTML reflects the live post-render DOM — a real content
    // page (incl. a rendered SPA) always has substantial HTML. Below this
    // threshold the page is an empty/error/redirect shell, so we ship innerText
    // and skip its (reflow-inducing) computation entirely on the common path.
    const MIN_HTML_FOR_EXTRACT = 2048;
    const out = { ...source, html, htmlTruncated, meta };
    if (html.length < MIN_HTML_FOR_EXTRACT) {
      let text = document.body ? (document.body.innerText || document.body.textContent || '') : '';
      out.textLength = text.length;
      out.truncated = false;
      if (text.length > maxChars) {
        text = text.substring(0, maxChars);
        out.truncated = true;
      }
      out.text = text;
    }
    return out;
  }

  // Self-contained for executeScript: never serialize subtree textContent (shadow CSS).
  function captureRenderedContent() {
    const cap = Math.max(1000, Math.min(80000, Number(maxChars) || 50000));
    const deadline = Date.now() + 80;
    const entries = [];
    let visited = 0;
    let shadows = 0;
    let scannedChars = 0;
    const start = selector ? document.querySelector(selector) : document.body;
    let truncated = false;
    const walk = (root, scope = 0, card = null, depth = 0, siblings = true) => {
      if (depth >= 80) { truncated = true; return; }
      for (let node = root; node && visited < 5000 && Date.now() < deadline; node = siblings ? node.nextSibling : null) {
        visited++;
        if (node.nodeType === 3) {
          const text = String(node.nodeValue || '').slice(0, Math.max(0, cap * 2 - scannedChars)).replace(/[\t ]+/g, ' ').trim();
          scannedChars += text.length;
          if (text) entries.push({text, scope, card});
          continue;
        }
        if (node.nodeType !== 1 && node.nodeType !== 11) continue;
        const tag = String(node.tagName || '').toLowerCase();
        const attr = name => node.getAttribute ? node.getAttribute(name) || '' : '';
        const role = attr('role');
        if (/^(script|style|noscript|template|svg|nav|aside|header|footer)$/.test(tag) ||
            /^(navigation|complementary|banner|contentinfo)$/.test(role) ||
            node.hidden || attr('aria-hidden') === 'true') continue;
        if (node.nodeType === 1) {
          const style = getComputedStyle(node);
          if (style.display === 'none' || style.visibility === 'hidden') continue;
        }
        let region = scope;
        if (tag === 'main' || role === 'main') region = Math.max(region, 2);
        if (tag === 'article') region = Math.max(region, 1);
        if ((tag === 'dialog' && node.open) || (role === 'dialog' && attr('aria-modal') === 'true')) region = 3;
        let group = card;
        if (/^(article|li|tr)$/.test(tag) || /^(listitem|row)$/.test(role) ||
            /(?:^|[-_\s])card(?:[-_\s]|$)/i.test(attr('class'))) group = {url: '', title: ''};
        if (tag === 'a') {
          if (!group) group = {url: '', title: ''};
          // The DOM-resolved href preserves signed query strings; never rebuild it.
          const href = String(node.href || '');
          if (!group.url && /^https?:\/\//i.test(href) && href.length <= 8192) group.url = href;
          if (!group.title) group.title = attr('title').slice(0, 512);
        }
        if (/^(img|video|audio|picture)$/.test(tag)) entries.push({media: true, scope: region, card: group});
        if (node.firstChild) walk(node.firstChild, region, group, depth + 1);
        if (node.shadowRoot && shadows++ < 40) walk(node.shadowRoot.firstChild, region, group, depth + 1);
      }
    };
    if (start) walk(start, 0, null, 0, false);
    truncated = truncated || visited >= 5000 || Date.now() >= deadline || scannedChars >= cap * 2;
    const preferred = entries.reduce((n, e) => Math.max(n, e.scope), 0);
    const parts = [];
    const groups = new Map();
    let chars = 0;
    let media_count = 0;
    for (const entry of entries) {
      if (entry.scope < preferred) continue;
      if (entry.media) { media_count = Math.min(1000, media_count + 1); continue; }
      if (chars < cap) {
        const piece = entry.text.slice(0, cap - chars);
        parts.push(piece); chars += piece.length + 1;
      }
      if (entry.card && (groups.has(entry.card) || groups.size < 100)) {
        const old = groups.get(entry.card) || '';
        groups.set(entry.card, (old + (old ? '\n' : '') + entry.text).slice(0, 2000));
      }
    }
    const records = [];
    const seen = new Set();
    let recordChars = 0;
    for (const [card, snippet] of groups) {
      if (!card.url || !snippet || seen.has(card.url) || records.length >= 40) continue;
      const title = (card.title || snippet.split('\n')[0]).slice(0, 512);
      const size = card.url.length + title.length + snippet.length;
      if (recordChars + size > cap) break;
      seen.add(card.url); recordChars += size;
      records.push({title, url: card.url, snippet});
    }
    // Text and records share the existing character budget, not two full captures.
    const capturedText = parts.join('\n');
    const text = capturedText.slice(0, Math.max(0, cap - recordChars));
    const signalText = capturedText.slice(0, 4000);
    const blocked = signalText.length < 2000 && records.length === 0 &&
      /(?:please (?:log in|sign in) to (?:continue|view|access)|verify (?:that )?you are human|complete the captcha|登录后(?:查看|继续)|请先登录)/i.test(signalText);
    const empty = !blocked && media_count === 0 && records.length === 0 &&
      /^(?:no (?:results|items|matches)(?: found)?[.!]?|暂无(?:结果|内容)|未找到相关结果)$/i.test(signalText.trim());
    truncated = truncated || records.length < groups.size || text.length < capturedText.length;
    return {text, records, media_count, empty, blocked, truncated};
  }
}

// ══════════════════════════════════════════
//  Execute JS — MV3 Compliant
// ══════════════════════════════════════════

async function cmdExecuteJs(params) {
  const tabId = params.tabId;
  const code = params.code;

  if (tabId == null) throw new Error('No tabId specified');
  if (!code) throw new Error('No code specified');

  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch (e) {
    throw new Error(`Tab ${tabId} not found: ${e.message}`);
  }

  if (tab.url && isProtectedUrl(tab.url)) {
    throw new Error(`Cannot execute JS in protected page: ${tab.url}`);
  }
  if (_isOwnServerTab(tab)) {
    throw _tofuError('Cannot execute JS in the Tofu client tab', 'precheck', { code: 'own_server_tab_protected' });
  }
  await _assertExpectedDomain(params, tab);

  // Try MAIN world first (full page context), fall back to ISOLATED
  for (const world of ['MAIN', 'ISOLATED']) {
    try {
      const results = await chrome.scripting.executeScript({
        target: _pageTarget(params),
        world,
        func: _executeInPage,
        args: [code],
      });

      if (results && results[0]) {
        const r = results[0].result;
        if (r && r.__error && world === 'MAIN' &&
            (r.message.includes('Content Security Policy') ||
             r.message.includes('unsafe-eval') ||
             r.message.includes("'eval'"))) {
          console.log(`[Bridge] MAIN world blocked by CSP on tab ${tabId}, trying ISOLATED`);
          continue;
        }
        return r;
      }
      return null;
    } catch (e) {
      if (world === 'MAIN') {
        console.log(`[Bridge] MAIN world failed on tab ${tabId}: ${e.message}, trying ISOLATED`);
        continue;
      }
      throw new Error(`JS execution failed: ${e.message}`);
    }
  }
  throw new Error('JS execution failed in both MAIN and ISOLATED worlds');
}

function _executeInPage(code) {
  try {
    const indirectEval = eval;
    const result = indirectEval(code);

    if (result && typeof result === 'object' && typeof result.then === 'function') {
      return result.then(v => {
        try { return JSON.parse(JSON.stringify(v)); } catch { return String(v); }
      }).catch(e => ({ __error: true, message: e.message || String(e) }));
    }

    try { return JSON.parse(JSON.stringify(result)); } catch { return String(result); }
  } catch (e) {
    return { __error: true, message: e.message || String(e) };
  }
}

// ══════════════════════════════════════════
//  Screenshot
// ══════════════════════════════════════════
//
// Two modes:
//   fullPage=true  (default) — uses chrome.debugger + CDP Page.captureScreenshot
//                              with captureBeyondViewport:true. Captures the
//                              ENTIRE scrollable page in one shot, triggering
//                              lazy-loaded content as it renders.
//                              Shows Chrome's "extension is debugging" banner
//                              while attached (detached immediately after).
//   fullPage=false — legacy chrome.tabs.captureVisibleTab path (viewport only).
//                    No debugger banner; used as automatic fallback if CDP
//                    fails (e.g. DevTools already attached to the tab).

const FULL_PAGE_MAX_HEIGHT_PX = 16000;  // Chrome texture/CDP safety cap

async function _cleanupSomOverlay(tabId) {
  if (tabId == null) return;
  try {
    await chrome.scripting.executeScript({
      target: { tabId: Number(tabId) },
      func: () => {
        const root = document.getElementById('tofu-som-overlay-root');
        if (root) root.remove();
      },
    });
  } catch (_) {
    // Best-effort cleanup; never fail a screenshot on protected/closed tabs.
  }
}

async function cmdScreenshotTab(params) {
  await _assertExpectedDomain(params);
  const format   = params.format || 'png';
  const quality  = params.quality || 80;
  const fullPage = params.fullPage !== false;  // default true

  // Resolve tabId — CDP requires an explicit tabId, so fetch the active one
  // if the caller didn't specify.
  let tabId = params.tabId;
  if (tabId == null) {
    const [activeTab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (!activeTab) throw new Error('No active tab available for screenshot');
    tabId = activeTab.id;
  }

  // Both CDP paths screenshot the target tab IN THE BACKGROUND — no tab
  // activation, no focus stealing. Only the last-resort captureVisibleTab path
  // must bring the tab to the front (the visible "navigation" flicker), so it
  // runs solely when every CDP attempt fails (e.g. DevTools already attached).
  try {
    if (fullPage) {
      try {
        return await _screenshotFullPageCDP(tabId, format, quality);
      } catch (err) {
        console.warn('[Screenshot] Full-page CDP failed, trying viewport CDP:', err && err.message);
        try {
          const res = await _screenshotViewportCDP(tabId, format, quality);
          res.fallbackReason = String((err && err.message) || err || 'full-page CDP failed');
          return res;
        } catch (err2) {
          console.warn('[Screenshot] Viewport CDP failed, falling back to captureVisibleTab:', err2 && err2.message);
          const res = await _screenshotViewport(tabId, format, quality);
          res.fullPage = false;
          res.fallbackReason = String((err2 && err2.message) || err2 || 'CDP unavailable');
          return res;
        }
      }
    }

    // Viewport-only request: still prefer the background CDP capture so we don't
    // yank the tab to the foreground; only fall back to captureVisibleTab if CDP
    // can't attach.
    try {
      return await _screenshotViewportCDP(tabId, format, quality);
    } catch (err) {
      console.warn('[Screenshot] Viewport CDP failed, falling back to captureVisibleTab:', err && err.message);
      const res = await _screenshotViewport(tabId, format, quality);
      res.fallbackReason = String((err && err.message) || err || 'CDP unavailable');
      return res;
    }
  } finally {
    if (params.keepOverlay !== true) {
      await _cleanupSomOverlay(tabId);
    }
  }
}

// A desktop-class viewport width forced via CDP so full-page capture is
// DECOUPLED from the user's real window size. If the user shrinks the window,
// a responsive page reflows to a narrow/mobile layout (or skips rendering
// off-viewport content); overriding device metrics to a stable large viewport
// makes it re-render the full desktop layout before we capture. Height floor
// gives lazy-loaded content a tall "viewport" so it triggers on reflow.
const FULL_PAGE_OVERRIDE_MIN_WIDTH_PX  = 1280;
const FULL_PAGE_OVERRIDE_MIN_HEIGHT_PX = 800;

// Layout-stability convergence params: after forcing the viewport we must wait
// for the page to finish reflowing AND for async result lists (flights, tickets)
// to render — a fixed sleep would either truncate a slow list or waste time on a
// fast one. We poll getLayoutMetrics until the content size stops changing for
// STABLE_READS consecutive polls (and readyState is 'complete'), capped so a
// perpetually-animating page can't hang the capture.
const STABILITY_MAX_WAIT_MS   = 4000;
const STABILITY_POLL_MS       = 200;
const STABILITY_STABLE_READS  = 2;   // consecutive unchanged reads to declare stable

// Poll until the CDP-reported content size is stable across STABLE_READS polls
// and document.readyState is 'complete', or the budget elapses. Returns the
// reason so the caller can log convergence vs timeout.
async function _waitForContentStable(target) {
  const deadline = Date.now() + STABILITY_MAX_WAIT_MS;
  let prevW = -1, prevH = -1;
  let stableCount = 0;
  while (Date.now() < deadline) {
    await new Promise(r => setTimeout(r, STABILITY_POLL_MS));

    let cs;
    try {
      const m = await chrome.debugger.sendCommand(target, 'Page.getLayoutMetrics');
      cs = m.cssContentSize || m.contentSize || { width: 0, height: 0 };
    } catch (e) {
      // A transient metrics error shouldn't abort — keep trying until deadline.
      continue;
    }

    let ready = true;
    try {
      const r = await chrome.debugger.sendCommand(target, 'Runtime.evaluate', {
        expression: "document.readyState === 'complete'",
        returnByValue: true,
      });
      ready = !!(r && r.result && r.result.value);
    } catch (e) {
      // If readyState can't be read, fall back to size-stability alone.
      ready = true;
    }

    const w = Math.ceil(cs.width);
    const h = Math.ceil(cs.height);
    if (ready && w === prevW && h === prevH) {
      stableCount += 1;
      if (stableCount >= STABILITY_STABLE_READS) {
        return { stable: true, width: w, height: h, waitedMs: STABILITY_MAX_WAIT_MS - (deadline - Date.now()) };
      }
    } else {
      stableCount = 0;
    }
    prevW = w;
    prevH = h;
  }
  return { stable: false, width: prevW, height: prevH, waitedMs: STABILITY_MAX_WAIT_MS };
}

async function _screenshotFullPageCDP(tabId, format, quality) {
  return _cdpRun(tabId, async (target) => {
    let overridden = false;
    try {

      // Page domain must be enabled before layout/screenshot commands
      await chrome.debugger.sendCommand(target, 'Page.enable');

    // Read the content size FIRST so we can size the forced viewport to it.
    const pre = await chrome.debugger.sendCommand(target, 'Page.getLayoutMetrics');
    const preCs = pre.cssContentSize || pre.contentSize || { width: 0, height: 0 };

    // Force a stable desktop viewport that is never smaller than the content —
    // independent of how small the user shrank the real window. deviceScaleFactor:1
    // and mobile:false keep it a plain desktop render at native resolution.
    const overrideWidth = Math.min(
      Math.max(Math.ceil(preCs.width), FULL_PAGE_OVERRIDE_MIN_WIDTH_PX),
      FULL_PAGE_MAX_HEIGHT_PX,
    );
    const overrideHeight = Math.min(
      Math.max(Math.ceil(preCs.height), FULL_PAGE_OVERRIDE_MIN_HEIGHT_PX),
      FULL_PAGE_MAX_HEIGHT_PX,
    );
    try {
      await chrome.debugger.sendCommand(target, 'Emulation.setDeviceMetricsOverride', {
        width: overrideWidth,
        height: overrideHeight,
        deviceScaleFactor: 1,
        mobile: false,
        screenWidth: overrideWidth,
        screenHeight: overrideHeight,
      });
      overridden = true;
      // Wait for the page to converge to the forced viewport instead of a
      // fixed sleep: reflow + async result lists (flights/tickets) may render
      // well after 350ms, and a fixed delay would capture a half-loaded page.
      const stab = await _waitForContentStable(target);
      if (!stab.stable) {
        console.warn('[Screenshot] content did not stabilize within budget; capturing best-effort at', stab.width + 'x' + stab.height);
      }
    } catch (errOverride) {
      // Non-fatal: if the override is rejected we still capture, just without
      // the window-size decoupling (better a viewport-derived shot than none).
      console.warn('[Screenshot] setDeviceMetricsOverride failed, capturing without override:', errOverride && errOverride.message);
      overridden = false;
    }

    // Re-measure AFTER the reflow so the clip matches the forced layout.
    const metrics = await chrome.debugger.sendCommand(target, 'Page.getLayoutMetrics');
    // Prefer CSS content size (Chromium 90+); fall back to legacy contentSize.
    const cs = metrics.cssContentSize || metrics.contentSize || { width: 0, height: 0 };
    const width  = Math.max(1, Math.ceil(cs.width));
    const height = Math.max(1, Math.ceil(cs.height));
    const clipHeight = Math.min(height, FULL_PAGE_MAX_HEIGHT_PX);

    const shotParams = {
      format,
      captureBeyondViewport: true,
      fromSurface: true,
      clip: { x: 0, y: 0, width, height: clipHeight, scale: 1 },
    };
    if (format === 'jpeg') shotParams.quality = quality;

    const shot = await chrome.debugger.sendCommand(target, 'Page.captureScreenshot', shotParams);
    if (!shot || !shot.data) throw new Error('CDP returned empty screenshot');

      const mime = format === 'jpeg' ? 'image/jpeg' : 'image/png';
      return {
        dataUrl: `data:${mime};base64,${shot.data}`,
        format,
        fullPage: true,
        width,
        height: clipHeight,
        contentHeight: height,
        truncatedHeight: height > FULL_PAGE_MAX_HEIGHT_PX,
      };
    } finally {
      // ALWAYS clear the override before releasing this lease. The broker may
      // keep the shared attachment alive for network/console capture.
      if (overridden) {
        try {
          await chrome.debugger.sendCommand(target, 'Emulation.clearDeviceMetricsOverride');
        } catch (errClear) {
          console.warn('[Screenshot] clearDeviceMetricsOverride failed:', errClear && errClear.message);
        }
      }
    }
  }, 'full-page-screenshot');
}

// Background viewport capture via CDP — captures the tab's current viewport
// WITHOUT activating/focusing it (unlike chrome.tabs.captureVisibleTab, which
// can only grab the foreground tab). captureBeyondViewport:false keeps it to
// the visible area, so it's fast and never triggers the tab-switch flicker.
async function _screenshotViewportCDP(tabId, format, quality) {
  return _cdpRun(tabId, async (target) => {
    await chrome.debugger.sendCommand(target, 'Page.enable');

    const shotParams = { format, captureBeyondViewport: false, fromSurface: true };
    if (format === 'jpeg') shotParams.quality = quality;

    const shot = await chrome.debugger.sendCommand(target, 'Page.captureScreenshot', shotParams);
    if (!shot || !shot.data) throw new Error('CDP returned empty screenshot');

    const mime = format === 'jpeg' ? 'image/jpeg' : 'image/png';
    return {
      dataUrl: `data:${mime};base64,${shot.data}`,
      format,
      fullPage: false,
    };
  }, 'viewport-screenshot');
}

async function _screenshotViewport(tabId, format, quality) {
  // Remember which tab was active so we can switch back
  let originalTabId = null;
  let targetWindowId = null;

  if (tabId) {
    const targetTab = await chrome.tabs.get(tabId);
    targetWindowId = targetTab.windowId;

    const [activeTab] = await chrome.tabs.query({ active: true, windowId: targetWindowId });
    if (activeTab) originalTabId = activeTab.id;

    // Activate the target tab (required by captureVisibleTab)
    if (originalTabId !== tabId) {
      await chrome.tabs.update(tabId, { active: true });
      await new Promise(r => setTimeout(r, 500));  // Wait for render
    }
  }

  const opts = { format };
  if (format === 'jpeg') opts.quality = quality;

  try {
    const dataUrl = await chrome.tabs.captureVisibleTab(targetWindowId, opts);

    // Switch back to the original tab silently
    if (originalTabId && originalTabId !== tabId) {
      await chrome.tabs.update(originalTabId, { active: true });
    }

    return { dataUrl, format, fullPage: false };
  } catch (err) {
    // Switch back even on error
    if (originalTabId && originalTabId !== tabId) {
      try { await chrome.tabs.update(originalTabId, { active: true }); } catch {}
    }
    throw err;
  }
}

// ══════════════════════════════════════════
//  Get Interactive Elements
// ══════════════════════════════════════════

async function cmdGetInteractiveElements(params) {
  const tabId = params.tabId;
  if (tabId == null) throw new Error('No tabId specified');
  if ((params.frameId != null && Number(params.frameId) !== 0) ||
      params.expectedDocumentId != null) {
    throw new Error('Interactive elements document targeting supports the main frame only');
  }

  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch (e) {
    throw new Error(`Tab ${tabId} not found: ${e.message}`);
  }

  if (tab.url && isProtectedUrl(tab.url)) {
    throw new Error(`Cannot read protected page: ${tab.url}`);
  }

  if (tab.status !== 'complete') {
    await waitForTabLoad(tabId, 10000);
  }

  const enumerate = () => chrome.scripting.executeScript({
    target: { tabId },
    func: _getInteractiveElements,
    args: [params.maxElements || 200, params.viewport || false],
  });

  let results = await enumerate();

  /* SPA shell race: tab.status==='complete' only means the INITIAL document
   * loaded; XHR-driven rendering lands later and an enumeration fired in the
   * gap returns zero elements, which the model experiences as "no element
   * matches" on a page that visibly has buttons. One bounded settle +
   * re-enumeration closes the gap; an empty second result is the truth. */
  let first = results && results[0] && results[0].result;
  if (!first || !Array.isArray(first.elements) || first.elements.length === 0) {
    await new Promise((resolve) => setTimeout(resolve, 1200));
    results = await enumerate();
  }

  // The tab snapshot preceded load/SPA waits and may now describe a different
  // document. Chrome identifies the document that executed this exact result;
  // URL and title must come from that same injected function, never tabs.get.
  const injection = results && results.length === 1 && results[0];
  const r = injection && injection.result;
  if (!injection || injection.frameId !== 0 ||
      typeof injection.documentId !== 'string' || !injection.documentId.trim() ||
      !r || !Array.isArray(r.elements) || typeof r.url !== 'string' || !r.url ||
      typeof r.title !== 'string') {
    throw new Error('Cannot verify interactive elements document identity');
  }
  r.documentIdentity = {tabId: Number(tabId), frameId: injection.frameId,
    documentId: injection.documentId};
  return r;
}

function _getInteractiveElements(maxElements, viewportOnly) {
  // Sample source metadata in this document, synchronously with enumeration.
  const source = {url: location.href, title: document.title || ''};
  // ★ SOTA Element Indexing System (Set-of-Marks style)
  // Each element gets a stable numeric index. LLM only needs to say click(3) instead of a long CSS selector.
  const selectors = [
    'a[href]',
    'button',
    'input',
    'select',
    'textarea',
    '[role="button"]',
    '[role="link"]',
    '[role="tab"]',
    '[role="menuitem"]',
    '[role="option"]',
    '[role="checkbox"]',
    '[role="radio"]',
    '[role="switch"]',
    '[onclick]',
    '[ng-click]',
    '[v-on\\:click]',
    '[@click]',
    'summary',
    'details',
    '[tabindex]',
    '[contenteditable="true"]',
  ];

  const allEls = document.querySelectorAll(selectors.join(','));
  const elements = [];
  const selectorMap = {};  // index → selector (for server-side caching)
  const seen = new Set();      // selector-string dedup
  const seenEls = new Set();   // element-identity dedup across both passes
  let index = 1;  // 1-based index

  const _isVisible = (el) => {
    if (el.offsetWidth === 0 && el.offsetHeight === 0) return false;
    const style = window.getComputedStyle(el);
    return !(style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0');
  };
  const _inViewport = (el) => {
    const rect = el.getBoundingClientRect();
    return !(rect.bottom < 0 || rect.top > window.innerHeight ||
             rect.right < 0 || rect.left > window.innerWidth);
  };

  // Build a concise CSS selector for an element
  const _conciseSelector = (el) => {
    if (el.id) return `#${CSS.escape(el.id)}`;
    const tag = el.tagName.toLowerCase();
    const classes = Array.from(el.classList).slice(0, 3).map(c => `.${CSS.escape(c)}`).join('');
    const nthType = (() => {
      const siblings = el.parentElement ? Array.from(el.parentElement.children).filter(s => s.tagName === el.tagName) : [];
      if (siblings.length <= 1) return '';
      const idx = siblings.indexOf(el) + 1;
      return `:nth-of-type(${idx})`;
    })();
    let selector = tag + classes + nthType;
    // Make it more specific by prepending parent
    if (el.parentElement && el.parentElement !== document.body && el.parentElement !== document.documentElement) {
      const parent = el.parentElement;
      if (parent.id) {
        selector = `#${CSS.escape(parent.id)} > ${selector}`;
      } else {
        const ptag = parent.tagName.toLowerCase();
        const pcls = Array.from(parent.classList).slice(0, 2).map(c => `.${CSS.escape(c)}`).join('');
        selector = ptag + pcls + ' > ' + selector;
      }
    }
    return selector;
  };

  // Gather useful info + push (shared by both passes). Returns true when added.
  const _pushElement = (el, extra) => {
    const selector = _conciseSelector(el);
    if (seen.has(selector)) return false;
    seen.add(selector);
    seenEls.add(el);
    const text = (el.innerText || el.textContent || '').trim().substring(0, 100);
    const tag = el.tagName.toLowerCase();
    const info = { index, selector, tag, text };
    if (el.href) info.href = el.href.substring(0, 200);
    if (el.type) info.type = el.type;
    if (el.name) info.name = el.name;
    if (el.value && tag === 'input') info.value = el.value.substring(0, 100);
    if (el.placeholder) info.placeholder = el.placeholder.substring(0, 100);
    if (el.getAttribute('aria-label')) info.ariaLabel = el.getAttribute('aria-label').substring(0, 100);
    if (el.getAttribute('title')) info.title = el.getAttribute('title').substring(0, 100);
    if (el.disabled) info.disabled = true;
    if (el.getAttribute('role')) info.role = el.getAttribute('role');
    if (el.checked !== undefined) info.checked = el.checked;
    if (el.selectedIndex !== undefined && tag === 'select') {
      info.selectedOption = el.options[el.selectedIndex]?.text?.substring(0, 50) || '';
    }
    if (extra) Object.assign(info, extra);

    // Position info (viewport-relative coordinates)
    const rect = el.getBoundingClientRect();
    info.rect = {
      x: Math.round(rect.x), y: Math.round(rect.y),
      w: Math.round(rect.width), h: Math.round(rect.height)
    };

    // ★ Store mapping: index → selector
    selectorMap[index] = selector;
    elements.push(info);
    index++;
    return true;
  };

  for (const el of allEls) {
    if (elements.length >= maxElements) break;
    if (!_isVisible(el)) continue;
    if (viewportOnly && !_inViewport(el)) continue;
    _pushElement(el);
  }

  // ── cursor:pointer sweep (v4.8) ─────────────────────────────────────
  // SPA frameworks (React/Vue/Angular) attach listeners at the ROOT, so a
  // clickable CARD is a plain <div> whose ONLY tell is the computed cursor.
  // Without this sweep such a page enumerates ZERO elements, text= clicks
  // can never resolve, and the model burns rounds on JS DOM archaeology
  // (the 2026-08-05 钱管家 card incident, conv msft42tqheea8x).
  const POINTER_SCAN_BUDGET = 8000;  // worst-case nodes to style-scan
  const cursorMemo = new Map();      // element → computed cursor (shared ancestors)
  const _cursorOf = (n) => {
    let c = cursorMemo.get(n);
    if (c === undefined) {
      c = window.getComputedStyle(n).cursor;
      cursorMemo.set(n, c);
    }
    return c;
  };
  let scanned = 0;
  let pointerAdded = 0;
  const descendants = document.body ? document.body.querySelectorAll('*') : [];
  for (const el of descendants) {
    if (elements.length >= maxElements || scanned >= POINTER_SCAN_BUDGET) break;
    scanned++;
    if (seenEls.has(el)) continue;
    if (el.offsetWidth === 0 && el.offsetHeight === 0) continue;
    const style = window.getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') continue;
    if (style.cursor !== 'pointer') continue;
    cursorMemo.set(el, 'pointer');
    // cursor INHERITS: every descendant of a clickable card also reports
    // pointer — keep only the OUTERMOST one (the card itself), or every
    // card would flood the list with its own children.
    let nested = false;
    for (let p = el.parentElement; p && p !== document.documentElement; p = p.parentElement) {
      if (_cursorOf(p) === 'pointer') { nested = true; break; }
    }
    if (nested) continue;
    if (viewportOnly && !_inViewport(el)) continue;
    if (_pushElement(el, { pointer: true })) pointerAdded++;
  }

  // ── custom-control sweep (v4.9) ─────────────────────────────────────
  // Component libraries (YourProvider MTD, Element-UI, Ant Design, …) hide the
  // real <input> (display:none / 0×0) and render a styled wrapper
  // (<label class="mtd-radio">, .el-checkbox, …). The hidden input fails
  // _isVisible, and the wrapper is usually not cursor:pointer, so NEITHER
  // the selector pass NOR the pointer sweep ever indexes them — the model
  // then cannot read/click/fill any custom radio, checkbox, select, or
  // dropdown option on such pages (the 2026-09-22 MLP CodeLab create-form
  // incident, conv mu8e3bdwdqovh6). This sweep surfaces the *visible*
  // wrapper with role + label + associated-control metadata so text=
  // resolution and CDP clicks can target it. The selector points at the
  // wrapper (a visible element the CDP locator can measure); the extension
  // forwards the interaction to the hidden control when needed.
  const CUSTOM_CONTROL_BUDGET = 8000;  // worst-case nodes to scan
  let customScanned = 0;
  let customAdded = 0;
  const _visibleBox = (el) => {
    const r = el.getBoundingClientRect();
    if (r.width === 0 && r.height === 0) return null;
    const cs = window.getComputedStyle(el);
    if (cs.display === 'none' || cs.visibility === 'hidden' || cs.opacity === '0') return null;
    return r;
  };
  // Find the visible wrapper for a hidden input. Walks up from the input
  // through label/control wrapper classes; falls back to a wrapping
  // <label> or the next visible sibling span.
  const _wrapperFor = (input) => {
    let node = input;
    for (let depth = 0; node && depth < 4; depth++) {
      const p = node.parentElement;
      if (!p || p === document.body) break;
      const cls = (p.className && p.className.baseVal !== undefined)
        ? '' : String(p.className || '');
      const isWrapper = p.tagName === 'LABEL' ||
        /(radio|checkbox|switch|select|check)-?(wrap|wrapper|inner|input|label)?/i.test(cls) ||
        /(mtd|el|ant)-/i.test(cls);
      if (isWrapper && _visibleBox(p)) return p;
      node = p;
    }
    // explicit <label for=id> association
    if (input.id) {
      const lab = document.querySelector(`label[for="${CSS.escape(input.id)}"]`);
      if (lab && _visibleBox(lab)) return lab;
    }
    return null;
  };
  const _labelText = (wrapper, input) => {
    const lab = wrapper.querySelector && wrapper.querySelector('.mtd-radio__label, .el-radio__label, .el-checkbox__label, .mtd-checkbox__label, label');
    const t = (lab ? lab.innerText : (wrapper.innerText || input.getAttribute('aria-label') || input.value || input.name || ''));
    return String(t || '').replace(/\s+/g, ' ').trim().substring(0, 60);
  };
  // Pass A: hidden radio/checkbox/switch inputs → visible wrapper.
  const hiddenInputs = document.querySelectorAll(
    'input[type=radio], input[type=checkbox]');
  for (const input of hiddenInputs) {
    if (elements.length >= maxElements || customScanned >= CUSTOM_CONTROL_BUDGET) break;
    customScanned++;
    // visible native inputs are already indexed by the selector pass.
    if (_visibleBox(input)) continue;
    const wrapper = _wrapperFor(input);
    if (!wrapper || seenEls.has(wrapper)) continue;
    const r = wrapper.getBoundingClientRect();
    if (viewportOnly && !_inViewport(wrapper)) continue;
    // index the wrapper; record the hidden input as the action target.
    const role = input.type === 'radio' ? 'radio' : 'checkbox';
    if (_pushElement(wrapper, {
        role, custom: true,
        text: _labelText(wrapper, input),
        checked: !!input.checked,
        disabled: !!input.disabled,
        targetSelector: _conciseSelector(input),
      })) customAdded++;
    void r;
  }
  // Pass B: visible combobox/select triggers (a div/input that opens a
  // dropdown) and any currently-open dropdown options. These let the model
  // click a select to open it, then click the revealed option.
  const comboCandidates = document.querySelectorAll(
    '[role="combobox"], [aria-haspopup="listbox"], ' +
    '.mtd-select__selection, .el-select__wrapper, .el-select, .mtd-select');
  for (const el of comboCandidates) {
    if (elements.length >= maxElements || customScanned >= CUSTOM_CONTROL_BUDGET) break;
    customScanned++;
    if (seenEls.has(el) || !_visibleBox(el)) continue;
    if (viewportOnly && !_inViewport(el)) continue;
    const inner = el.querySelector('input') || el;
    if (_pushElement(inner, {
        role: 'combobox', custom: true,
        text: (inner.value || inner.getAttribute('placeholder') || el.innerText || '').replace(/\s+/g, ' ').trim().substring(0, 60),
        targetSelector: _conciseSelector(el),
      })) customAdded++;
  }
  const openOptions = document.querySelectorAll(
    '[role="option"], [role="menuitem"], ' +
    '.mtd-select-dropdown__item, .el-select-dropdown__item, ' +
    '.el-select-dropdown li, .mtd-select-dropdown li');
  for (const el of openOptions) {
    if (elements.length >= maxElements || customScanned >= CUSTOM_CONTROL_BUDGET) break;
    customScanned++;
    if (seenEls.has(el) || !_visibleBox(el)) continue;
    if (_pushElement(el, {
        role: 'option', custom: true,
        text: (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().substring(0, 60),
      })) customAdded++;
  }

  // Canvas detection
  const canvases = document.querySelectorAll('canvas');
  const svgs = document.querySelectorAll('svg');
  const canvasDetected = canvases.length > 0 && elements.length < 10;

  // ★ Return selectorMap for server-side caching
  const result = { ...source, elements, total: allEls.length + pointerAdded + customAdded, selectorMap };
  if (pointerAdded) result.pointerSweep = { scanned, added: pointerAdded };
  if (customAdded) result.customControlSweep = { scanned: customScanned, added: customAdded };

  // ★ Page scroll info
  result.scroll = {
    scrollY: Math.round(window.scrollY),
    scrollHeight: document.documentElement.scrollHeight,
    viewportHeight: window.innerHeight,
    viewportWidth: window.innerWidth,
    scrollPercent: Math.round((window.scrollY / Math.max(1, document.documentElement.scrollHeight - window.innerHeight)) * 100),
  };

  if (canvasDetected) {
    result.canvasDetected = true;
    result.canvasCount = canvases.length;
    result.svgCount = svgs.length;
    result.hint = "⚠️ This page uses Canvas/SVG rendering. Use browser_screenshot to see layout, browser_execute_js to access app data.";
  }
  return result;
}

// ══════════════════════════════════════════
//  Summarize Page
// ══════════════════════════════════════════

async function cmdSummarizePage(params) {
  const tabId = params.tabId;
  if (tabId == null) throw new Error('No tabId specified');

  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch (e) {
    throw new Error(`Tab ${tabId} not found: ${e.message}`);
  }

  if (tab.url && isProtectedUrl(tab.url)) {
    throw new Error(`Cannot read protected page: ${tab.url}`);
  }

  if (tab.status !== 'complete') {
    await waitForTabLoad(tabId, 10000);
  }

  const results = await chrome.scripting.executeScript({
    target: { tabId },
    func: _summarizePage,
    args: [],
  });

  if (results && results[0] && results[0].result) {
    const r = results[0].result;
    r.title = tab.title || '';
    r.url = tab.url || '';
    return r;
  }
  return { error: 'Failed to summarize page' };
}

function _summarizePage() {
  const detectFramework = () => {
    if (window.__VUE_DEVTOOLS_GLOBAL_HOOK__ || window.Vue) return 'Vue';
    if (window.__REACT_DEVTOOLS_GLOBAL_HOOK__ || window.React) return 'React';
    if (window.angular) return 'Angular';
    if (window.jQuery) return 'jQuery';
    if (window.graph?.getNodes || window.G6) return 'G6 (Graph)';
    if (window.echarts) return 'ECharts';
    if (window.d3) return 'D3';
    return 'Unknown/Vanilla';
  };

  const getSelector = (el) => {
    if (el.id) return '#' + CSS.escape(el.id);
    const tag = el.tagName.toLowerCase();
    const classes = Array.from(el.classList).slice(0, 2).map(c => '.' + CSS.escape(c)).join('');
    return tag + classes;
  };

  const canvases = document.querySelectorAll('canvas');
  const svgs = document.querySelectorAll('svg');

  return {
    title: document.title,
    url: location.href,
    framework: detectFramework(),
    canvasCount: canvases.length,
    svgCount: svgs.length,
    domElementCount: document.documentElement.querySelectorAll('*').length,
    mainButtons: Array.from(document.querySelectorAll('button, [role="button"], [onclick]'))
      .slice(0, 20)
      .map(el => ({ text: (el.innerText || el.textContent || '').trim().substring(0, 50), selector: getSelector(el) })),
    mainLinks: Array.from(document.querySelectorAll('a[href]'))
      .slice(0, 20)
      .map(el => ({ text: (el.innerText || el.textContent || '').trim().substring(0, 50), href: el.href })),
    forms: Array.from(document.querySelectorAll('form'))
      .map(f => ({
        action: f.action,
        method: f.method,
        inputCount: f.querySelectorAll('input,select,textarea,button').length
      })),
    tables: Array.from(document.querySelectorAll('table'))
      .map(t => ({ rows: t.rows?.length || 0, cols: t.rows[0]?.cells?.length || 0 })),
    hasModal: !!(document.querySelector('[role="dialog"]') || document.querySelector('.modal, .popup, [class*="modal"], [class*="dialog"]')),
    inputs: Array.from(document.querySelectorAll('input:not([type="hidden"]), textarea'))
      .slice(0, 15)
      .map(el => ({ type: el.type, name: el.name, placeholder: el.placeholder?.substring(0, 30) })),
  };
}

// ══════════════════════════════════════════
//  Get App State (Vue/React/G6 data layer)
// ══════════════════════════════════════════

async function cmdGetAppState(params) {
  const tabId = params.tabId;
  if (tabId == null) throw new Error('No tabId specified');

  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch (e) {
    throw new Error(`Tab ${tabId} not found: ${e.message}`);
  }

  if (tab.url && isProtectedUrl(tab.url)) {
    throw new Error(`Cannot read protected page: ${tab.url}`);
  }
  await _assertExpectedDomain(params, tab);

  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    world: 'MAIN',
    func: _getAppState,
    args: [params.depth || 'shallow'],
  });

  if (results && results[0] && results[0].result) {
    return results[0].result;
  }
  return { error: 'Failed to get app state' };
}

function _getAppState(depth) {
  const result = { framework: null, depth: String(depth || 'shallow'), data: {}, chartData: null, globalVars: {} };

  // Detect Vue
  if (window.__VUE_DEVTOOLS_GLOBAL_HOOK__ || window.Vue) {
    result.framework = 'Vue';
    try {
      const apps = document.querySelectorAll('[data-v-app], #app, .app, [id^="vue"]');
      for (const appEl of apps) {
        if (appEl.__vue_app__?._instance) {
          const vm = appEl.__vue_app__._instance;
          const gp = vm.appContext?.config?.globalProperties || {};
          result.vueInstance = {
            globalPropertyKeys: Object.keys(gp).slice(0, 50),
            hasRouter: !!gp.$router,
            hasStore: !!gp.$store,
          };
          // Try to extract component tree (simplified)
          try {
            const compTree = [];
            const processComp = (comp, depth = 0) => {
              if (depth > 3 || !comp) return;
              compTree.push({
                name: comp.type?.name || comp.type?.__name || 'Anonymous',
                hasChildren: !!(comp.subTree?.children || comp.component?.subTree),
              });
              if (comp.subTree?.component) processComp(comp.subTree.component, depth + 1);
            };
            if (vm.component) processComp(vm.component);
            result.vueInstance.componentTree = compTree.slice(0, 20);
          } catch (e) {}
          break;
        }
      }
    } catch (e) {
      result.vueError = e.message;
    }
  }

  // Detect React
  if (window.__REACT_DEVTOOLS_GLOBAL_HOOK__ || window.React) {
    result.framework = 'React';
    result.reactVersion = window.React?.version || 'unknown';
  }

  // Detect G6 graph library
  if (window.graph?.getNodes || window.G6) {
    result.chartLib = 'G6';
    try {
      const g = window.graph || (window.G6?.instances?.[0]);
      if (g) {
        result.chartData = {
          nodes: (g.getNodes?.() || []).map(n => {
            const model = n.getModel?.() || n;
            return { id: n.getID?.() || model.id, label: model.label || model.title, type: model.type };
          }).slice(0, 50),
          edges: (g.getEdges?.() || []).map(e => {
            const model = e.getModel?.() || e;
            return { source: model.source, target: model.target, label: model.label };
          }).slice(0, 50),
        };
      }
    } catch (e) {
      result.chartError = e.message;
    }
  }

  // Detect ECharts
  if (window.echarts?.getInstanceByDom) {
    result.chartLib = 'ECharts';
    try {
      const charts = Array.from(document.querySelectorAll('.echart, [data-echarts]'));
      result.chartData = { chartCount: charts.length, series: [] };
    } catch (e) {}
  }

  // Common global variables that might be useful
  const interestingGlobals = ['apiBase', 'API_BASE', 'config', 'CONFIG', 'store', 'state', 'appData', 'pageData', 'taskData', 'experimentData'];
  for (const key of interestingGlobals) {
    if (window[key] !== undefined) {
      try {
        result.globalVars[key] = JSON.parse(JSON.stringify(window[key]));
      } catch {
        result.globalVars[key] = String(window[key]).substring(0, 500);
      }
    }
  }

  return result;
}

// ══════════════════════════════════════════
//  Trusted Input (CDP)
// ══════════════════════════════════════════
// Synthetic JS events (el.dispatchEvent) carry isTrusted=false — some sites
// ignore them, and CSS :hover never fires at all. chrome.debugger's
// Input.dispatch* events are REAL input as far as the page is concerned.
// Same attach/detach pattern as the screenshot path: the "debugging" banner
// flashes only for the duration of the command, and every failure falls
// back to the synthetic path (e.g. DevTools already attached to the tab).

async function _acquireCdp(tabId, purpose) {
  const normalizedTabId = Number(tabId);
  if (!Number.isInteger(normalizedTabId) || normalizedTabId <= 0) {
    throw new Error('A valid tabId is required for DevTools access');
  }
  // A release removes the session only after Chrome confirms detach. Wait for
  // that transition before attempting a new attach to the same target.
  for (;;) {
    let session = _cdpSessions.get(normalizedTabId);
    if (session && session.closing) {
      await Promise.race([
        session.closing.catch(() => {}),
        new Promise((resolve) => setTimeout(resolve, CDP_SETTLE_TIMEOUT_MS)),
      ]);
      if (session.closing && !session.detached && _cdpSessions.get(normalizedTabId) === session) {
        // Reconcile against Chrome's real debugger targets instead of blindly
        // deleting a still-attached session and colliding on attach.
        let stillAttached = true;
        if (chrome.debugger && typeof chrome.debugger.getTargets === 'function') {
          try {
            const targets = await chrome.debugger.getTargets();
            stillAttached = Array.isArray(targets) && targets.some(
              (t) => Number(t && t.tabId) === normalizedTabId && t.attached,
            );
          } catch (_) {}
        }
        if (stillAttached) {
          throw new Error('Previous DevTools detach is still pending for this tab');
        }
        session.attached = false;
        session.detached = true;
        _cdpSessions.delete(normalizedTabId);
      }
      continue;
    }
    if (!session) {
      const target = { tabId: normalizedTabId };
      session = {
        tabId: normalizedTabId,
        target,
        holders: new Map(),
        domains: new Map(), // domain -> Set<leaseId>
        tail: Promise.resolve(),
        attached: false,
        detached: false,
        closing: null,
      };
      _cdpSessions.set(normalizedTabId, session);
      session.attachPromise = chrome.debugger.attach(target, '1.3')
        .then(() => { session.attached = true; })
        .catch((error) => {
          session.detached = true;
          if (_cdpSessions.get(normalizedTabId) === session) {
            _cdpSessions.delete(normalizedTabId);
          }
          throw error;
        });
    }
    await session.attachPromise;
    if (session.detached || _cdpSessions.get(normalizedTabId) !== session) {
      throw new Error('Chrome detached the DevTools session while it was starting');
    }
    const leaseId = `${normalizedTabId}:${++_cdpLeaseSequence}`;
    session.holders.set(leaseId, {
      purpose: String(purpose || 'command').slice(0, 80),
      acquiredAt: Date.now(),
    });
    return {tabId: normalizedTabId, target: session.target, leaseId, session};
  }
}

async function _enableCdpDomain(lease, domain, params) {
  const session = lease && lease.session;
  if (!session || session.detached) {
    throw new Error('DevTools session is no longer attached');
  }
  if (!session.domains) session.domains = new Map();
  let holders = session.domains.get(domain);
  const firstHolder = !holders || holders.size === 0;
  if (!holders) {
    holders = new Set();
    session.domains.set(domain, holders);
  }
  holders.add(lease.leaseId);
  if (firstHolder || params !== undefined) {
    try {
      await chrome.debugger.sendCommand(
        lease.target,
        `${domain}.enable`,
        ...(params !== undefined ? [params] : []),
      );
    } catch (error) {
      holders.delete(lease.leaseId);
      if (holders.size === 0) session.domains.delete(domain);
      throw error;
    }
  }
}

async function _disableCdpDomain(lease, domain) {
  const session = lease && lease.session;
  if (!session || !session.domains) return;
  const holders = session.domains.get(domain);
  if (!holders) return;
  holders.delete(lease.leaseId);
  if (holders.size > 0) return;
  session.domains.delete(domain);
  if (session.detached || session.closing) return;
  try {
    await chrome.debugger.sendCommand(lease.target, `${domain}.disable`);
  } catch (_) {}
}

async function _releaseCdp(lease) {
  if (!lease || lease.released) return;
  lease.released = true;
  const session = lease.session;
  if (!session) return;
  session.holders.delete(lease.leaseId);
  // Release any CDP domains held exclusively by this lease when other leases
  // still share the physical debugger attachment.
  if (session.domains && session.holders.size > 0 && !session.detached && !session.closing) {
    const domainsToDisable = [];
    for (const [domain, holders] of session.domains.entries()) {
      if (holders.delete(lease.leaseId) && holders.size === 0) {
        session.domains.delete(domain);
        domainsToDisable.push(domain);
      }
    }
    if (domainsToDisable.length > 0) {
      await _runWithCdpLease(lease, async (target) => {
        for (const domain of domainsToDisable) {
          await chrome.debugger.sendCommand(target, `${domain}.disable`).catch(() => {});
        }
      }).catch(() => {});
    }
  } else if (session.domains) {
    for (const [domain, holders] of session.domains.entries()) {
      holders.delete(lease.leaseId);
      if (holders.size === 0) session.domains.delete(domain);
    }
  }
  if (session.holders.size || session.closing || session.detached ||
      _cdpSessions.get(lease.tabId) !== session) return;
  session.closing = (async () => {
    try {
      // A hung detach must not wedge this broker (or any capture waiting
      // on the stop path) — give up waiting; onDetach reconciles the session
      // whenever Chrome eventually settles the call.
      await withTimeout(chrome.debugger.detach(session.target),
                        CDP_SETTLE_TIMEOUT_MS, 'DevTools detach timed out');
    } catch (_) {
      // Chrome may already have detached because the user opened DevTools or
      // closed the tab. Either way this broker no longer owns the target.
    } finally {
      session.attached = false;
      session.detached = true;
      if (_cdpSessions.get(lease.tabId) === session) {
        _cdpSessions.delete(lease.tabId);
      }
    }
  })();
  await session.closing;
}

function _onCdpDebuggerDetach(source, reason) {
  const tabId = Number(source && source.tabId);
  const session = _cdpSessions.get(tabId);
  if (!session) return;
  session.attached = false;
  session.detached = true;
  session.detachReason = String(reason || 'detached').slice(0, 120);
  _cdpSessions.delete(tabId);
  const debug = _debugSessions.get(tabId);
  if (debug) {
    _debugSessions.delete(tabId);
    debug.active = false;
    debug.detachReason = session.detachReason;
    if (debug.expiryTimer) clearTimeout(debug.expiryTimer);
    if (debug.pauseFailsafe) clearTimeout(debug.pauseFailsafe);
    _rememberDevtoolsSnapshot(tabId, {
      url: debug.url, entries: debug.consoleEntries,
      droppedEntries: debug.droppedConsoleEntries, capturedAt: Date.now(),
    });
  }
}

async function _runWithCdpLease(lease, fn) {
  const session = lease && lease.session;
  if (!session || session.detached) {
    throw new Error('DevTools session is no longer attached');
  }
  const run = session.tail.catch(() => {}).then(() => {
    if (session.detached) throw new Error('DevTools session was detached');
    return fn(lease.target);
  });
  session.tail = run.catch(() => {});
  return run;
}

async function _cdpRun(tabId, fn, purpose = 'command') {
  const lease = await _acquireCdp(tabId, purpose);
  try {
    return await _runWithCdpLease(lease, fn);
  } finally {
    await _releaseCdp(lease);
  }
}

// ── Actionability taxonomy (v5.7.0, mirrors 1024-browser TARGET_*) ─────
// Every interaction failure is classified so the model can tell WHY an
// action could not be applied and choose a real next step instead of a
// blind retry. Codes are stable strings; tofu-server surfaces them verbatim.
// All dependencies travel with the function serialized by Chrome.
// This page-local owner needs no worker globals, persistent injection or eval.
function _pageInteraction(operation, args) {
  const TARGET = {
    NOT_FOUND: 'TARGET_NOT_FOUND',
    DETACHED: 'TARGET_DETACHED',
    NOT_VISIBLE: 'TARGET_NOT_VISIBLE',
    DISABLED: 'TARGET_DISABLED',
    OBSCURED: 'TARGET_OBSCURED',
    NOT_EDITABLE: 'TARGET_NOT_EDITABLE',
    NOT_CHECKABLE: 'TARGET_NOT_CHECKABLE',
    NOT_SELECTABLE: 'TARGET_NOT_SELECTABLE',
  };

  function _rendered(el) {
    if (!el || !el.getBoundingClientRect) return false;
    const r = el.getBoundingClientRect();
    if (r.width === 0 && r.height === 0) return false;
    const cs = window.getComputedStyle(el);
    return !(cs.display === 'none' || cs.visibility === 'hidden' || cs.opacity === '0');
  }

  function _checkableProxy(input) {
    let node = input;
    for (let depth = 0; node && depth < 5; depth++) {
      const p = node.parentElement || (node.parentNode && node.parentNode.host) || null;
      if (!p || p === document.body || p === document.documentElement) break;
      const role = (p.getAttribute && p.getAttribute('role')) || '';
      const cls = (p.className && p.className.baseVal !== undefined)
        ? '' : String(p.className || '');
      const isWrapper = p.tagName === 'LABEL' ||
        /^(radio|checkbox|switch|button|toggle)$/.test(role) ||
        /(radio|checkbox|switch|toggle|check)-?(wrap|wrapper|inner|input|label|button)?/i.test(cls) ||
        /(mtd|el|ant|van|nut|arco)-.*(radio|checkbox|switch|select|check)/i.test(cls);
      if (isWrapper && _rendered(p)) return p;
      node = p;
    }
    if (input.id) {
      const rootNode = typeof input.getRootNode === 'function' ? input.getRootNode() : document;
      const scope = rootNode && typeof rootNode.querySelector === 'function' ? rootNode : document;
      const lab = scope.querySelector(`label[for="${CSS.escape(input.id)}"]`) || _deepQuery(`label[for="${CSS.escape(input.id)}"]`);
      if (lab && _rendered(lab)) return lab;
    }
    // Wrapping <label> ancestor even without a recognised class.
    const wrapLabel = input.closest && input.closest('label');
    if (wrapLabel && _rendered(wrapLabel)) return wrapLabel;
    return null;
  }

  function _isCheckable(el) {
    if (!el || !el.tagName) return false;
    const role = (el.getAttribute && el.getAttribute('role')) || '';
    if (/^(radio|checkbox|switch|menuitemcheckbox|menuitemradio)$/.test(role)) return true;
    return el.tagName === 'INPUT' && /^(radio|checkbox)$/.test((el.type || '').toLowerCase());
  }

  function _resolveCheckable(el) {
    if (!el) return null;
    if (_isCheckable(el) && el.tagName === 'INPUT') {
      return { input: el, proxy: _rendered(el) ? el : (_checkableProxy(el) || el) };
    }
    if (_isCheckable(el) && el.tagName !== 'INPUT') {
      const inner = el.querySelector && el.querySelector('input[type=radio],input[type=checkbox]');
      return { input: inner || null, proxy: el, ariaOnly: !inner };
    }
    const inner = el.querySelector && el.querySelector('input[type=radio],input[type=checkbox]');
    if (inner) return { input: inner, proxy: _rendered(el) ? el : (_checkableProxy(inner) || el) };
    const lab = el.closest && el.closest('label');
    if (lab) {
      const li = lab.querySelector('input[type=radio],input[type=checkbox]');
      if (li) return { input: li, proxy: lab };
    }
    return null;
  }

  function _deepQuery(selector, root = document) {
    if (!selector) return null;
    const raw = String(selector).trim();
    if (!raw) return null;
    if (raw.includes('>>>')) {
      const parts = raw.split('>>>').map(s => s.trim()).filter(Boolean);
      let current = root;
      for (let i = 0; i < parts.length; i++) {
        if (!current) return null;
        const found = _deepQuery(parts[i], current);
        if (!found) return null;
        current = (i < parts.length - 1 && found.shadowRoot) ? found.shadowRoot : found;
      }
      return current;
    }
    try {
      const direct = root.querySelector(raw);
      if (direct) return direct;
    } catch (_) {
      return null;
    }
    const queue = [root];
    const visited = new Set([root]);
    let shadows = 0;
    while (queue.length && shadows < 256) {
      const scope = queue.shift();
      const hosts = scope.querySelectorAll ? scope.querySelectorAll('*') : [];
      for (const node of hosts) {
        if (node.shadowRoot && !visited.has(node.shadowRoot)) {
          visited.add(node.shadowRoot);
          shadows += 1;
          try {
            const hit = node.shadowRoot.querySelector(raw);
            if (hit) return hit;
          } catch (_) {}
          queue.push(node.shadowRoot);
        }
      }
    }
    return null;
  }

  function _deepQueryAll(selector, root = document) {
    const out = [];
    const seen = new Set();
    const queue = [root];
    const visited = new Set([root]);
    let shadows = 0;
    while (queue.length && shadows < 256) {
      const scope = queue.shift();
      try {
        for (const el of scope.querySelectorAll(selector)) {
          if (!seen.has(el)) { seen.add(el); out.push(el); }
        }
      } catch (_) {}
      const hosts = scope.querySelectorAll ? scope.querySelectorAll('*') : [];
      for (const node of hosts) {
        if (node.shadowRoot && !visited.has(node.shadowRoot)) {
          visited.add(node.shadowRoot);
          shadows += 1;
          queue.push(node.shadowRoot);
        }
      }
    }
    return out;
  }

  function _queryTarget(selector, ref) {
    if (ref) {
      const reg = document[Symbol.for('tofu.pageRefRegistry')];
      const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
      const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
      if (resolved && resolved.isConnected !== false) return resolved;
      const escaped = String(ref).replace(/\\/g, '\\\\').replace(/"/g, '\\"');
      return _deepQuery(`[data-tofu-ref="${escaped}"]`);
    }
    return selector ? _deepQuery(selector) : null;
  }

  function _deepElementFromPoint(x, y) {
    let root = document;
    let hit = null;
    const seen = new Set();
    for (let depth = 0; depth < 32 && root && typeof root.elementFromPoint === 'function'; depth++) {
      const next = root.elementFromPoint(x, y);
      if (!next || next === hit || seen.has(next)) break;
      seen.add(next);
      hit = next;
      if (hit.shadowRoot && typeof hit.shadowRoot.elementFromPoint === 'function') {
        root = hit.shadowRoot;
      } else {
        break;
      }
    }
    return hit;
  }

  function _composedContains(ancestor, node) {
    if (!ancestor || !node) return false;
    if (ancestor === node) return true;
    if (typeof ancestor.contains === 'function' && ancestor.contains(node)) return true;
    let cur = node;
    let steps = 0;
    while (cur && steps < 128) {
      steps += 1;
      if (cur === ancestor) return true;
      cur = cur.parentNode || cur.host || null;
    }
    return false;
  }

  function _actionablePoint(selector, scrollTo, forwardTarget, ref) {
    const el = _queryTarget(selector, ref);
    if (!el) {
      return ref
        ? { error: `Element ref "${ref}" is no longer in the document. Take a fresh browser_snapshot.`, targetCode: TARGET.DETACHED }
        : { error: `Element not found: ${selector}`, targetCode: TARGET.NOT_FOUND };
    }
    if (el.isConnected === false) return { error: 'Element left the document', targetCode: TARGET.DETACHED };

    // Forwarding: a custom-control wrapper carries the hidden input it drives.
    // Prefer interacting with the real control; fall back to the wrapper when
    // the control is itself hidden (the common MTD/Element/AntD case).
    let target = el;
    let forwarded = false;
    if (forwardTarget) {
      const real = _deepQuery(forwardTarget);
      if (real) { target = real; forwarded = true; }
    }
    if (target.disabled || (target.closest && target.closest('[disabled],fieldset[disabled]'))) {
      return { error: 'Element is disabled', targetCode: TARGET.DISABLED,
               tag: target.tagName.toLowerCase() };
    }
    // Pick a visible point: the real control if rendered, else its proxy/wrapper.
    let pointEl = target;
    if (!_rendered(pointEl)) {
      const proxy = _isCheckable(target) ? _checkableProxy(target) : null;
      if (proxy && _rendered(proxy)) pointEl = proxy;
      else if (forwarded && _rendered(el)) pointEl = el;
      else return { error: 'Element is not visible', targetCode: TARGET.NOT_VISIBLE,
                    tag: target.tagName.toLowerCase() };
    }
    if (scrollTo) pointEl.scrollIntoView({ behavior: 'instant', block: 'center' });
    const r = pointEl.getBoundingClientRect();
    const x = r.left + r.width / 2;
    const y = r.top + r.height / 2;
    // Obscured check: descend through open shadow roots via _deepElementFromPoint
    // and check composed-tree ancestry so a shadow host never falsely obscures
    // its own shadow-DOM target.
    const top = _deepElementFromPoint(x, y);
    const topIsOwnShadowHostWithoutDeepHit = !!(
      top && top.shadowRoot && typeof top.shadowRoot.elementFromPoint !== 'function'
      && (_composedContains(top, pointEl) || _composedContains(top, target))
    );
    if (top && top !== pointEl && !_composedContains(pointEl, top) && !_composedContains(target, top)
        && !topIsOwnShadowHostWithoutDeepHit) {
      const cs = window.getComputedStyle(top);
      if (cs.pointerEvents !== 'none' && cs.visibility !== 'hidden' && cs.display !== 'none') {
        return { error: 'Element is obscured by another element',
                 targetCode: TARGET.OBSCURED,
                 obscuring: top.tagName.toLowerCase() +
                   (top.className && top.className.baseVal === undefined
                     ? '.' + String(top.className).trim().split(/\s+/).slice(0, 2).join('.')
                     : ''), };
      }
    }
    return {
      ok: true, x, y,
      tag: target.tagName.toLowerCase(),
      text: (pointEl.innerText || target.innerText || '').trim().substring(0, 100),
      forwarded,
      // Let the synthetic path act on the real control (hidden ok) when we
      // resolved one; otherwise it dispatches at the visible point element.
      targetSelector: forwarded ? forwardTarget : selector,
      pointIsProxy: pointEl !== target,
    };
  }

  function _locateElement(selector, scrollTo, forwardTarget, ref) {
    const res = _actionablePoint(selector, scrollTo, forwardTarget, ref);
    if (res.error) return { error: res.error, targetCode: res.targetCode, obscuring: res.obscuring };
    return { x: res.x, y: res.y, tag: res.tag, text: res.text, forwarded: res.forwarded };
  }

  function _clickElement(selector, rightClick, scrollTo, forwardTarget, ref) {
    const el = _queryTarget(selector, ref);
    if (!el) return { clicked: false, error: ref
                      ? `Element ref "${ref}" is no longer in the document. Take a fresh browser_snapshot.`
                      : `Element not found: ${selector}`,
                      targetCode: ref ? TARGET.DETACHED : TARGET.NOT_FOUND };
    // Forward custom controls to their real (possibly hidden) input: dispatch
    // the trusted-equivalent event sequence at the visible point element but
    // call .click() on the control so native checked toggling + framework
    // handlers fire on the right node.
    let control = el;
    let forwarded = false;
    if (forwardTarget) {
      const real = _deepQuery(forwardTarget);
      if (real) { control = real; forwarded = true; }
    }
    if (control.disabled || (control.closest && control.closest('[disabled],fieldset[disabled]'))) {
      return { clicked: false, error: 'Element is disabled', targetCode: TARGET.DISABLED,
               tag: control.tagName.toLowerCase() };
    }

    // Scroll into view
    if (scrollTo) {
      el.scrollIntoView({ behavior: 'instant', block: 'center' });
    }

    const rect = el.getBoundingClientRect();
    const x = rect.left + rect.width / 2;
    const y = rect.top + rect.height / 2;

    if (rightClick) {
      // Dispatch contextmenu event (right-click)
      const contextEvent = new MouseEvent('contextmenu', {
        bubbles: true, cancelable: true, view: window,
        clientX: x, clientY: y, button: 2,
      });
      el.dispatchEvent(contextEvent);
      return {
        clicked: true, rightClick: true,
        tag: el.tagName.toLowerCase(),
        text: (el.innerText || '').trim().substring(0, 100),
        position: { x: Math.round(x), y: Math.round(y) },
      };
    }

    // Standard left-click sequence: mousedown → mouseup → click on the
    // visible element (this is what real users hit and what overlays expect).
    for (const eventType of ['mousedown', 'mouseup', 'click']) {
      const event = new MouseEvent(eventType, {
        bubbles: true, cancelable: true, view: window,
        clientX: x, clientY: y, button: 0,
      });
      el.dispatchEvent(event);
    }

    // Also call .click() on the resolved control for good measure (some
    // frameworks only listen for this, and a hidden input needs its own
    // .click() to toggle checked when the wrapper's listeners don't forward).
    try { control.click(); } catch {}

    return {
      clicked: true, rightClick: false,
      tag: el.tagName.toLowerCase(),
      text: (el.innerText || '').trim().substring(0, 100),
      position: { x: Math.round(x), y: Math.round(y) },
    };
  }

  function _setChecked(selector, forwardTarget, wantChecked, scrollTo, ref) {
    const start = _queryTarget(selector, ref);
    if (!start) return { applied: false, error: ref
                         ? `Element ref "${ref}" is no longer in the document. Take a fresh browser_snapshot.`
                         : `Element not found: ${selector}`,
                         targetCode: ref ? TARGET.DETACHED : TARGET.NOT_FOUND };
    const forwardEl = forwardTarget ? _deepQuery(forwardTarget) : null;
    const res = _resolveCheckable(forwardEl || start) || _resolveCheckable(start);
    if (!res) return { applied: false, error: 'Target is not a checkable control',
                       targetCode: TARGET.NOT_CHECKABLE,
                       tag: start.tagName.toLowerCase() };
    const { input, proxy } = res;
    const disabled = (input && input.disabled) ||
      (proxy && proxy.getAttribute && proxy.getAttribute('aria-disabled') === 'true') ||
      (proxy && proxy.closest && proxy.closest('[disabled],fieldset[disabled]'));
    if (disabled) return { applied: false, error: 'Control is disabled',
                           targetCode: TARGET.DISABLED };

    const readState = () => input ? !!input.checked
      : (proxy.getAttribute('aria-checked') === 'true');
    const before = readState();
    if (before === wantChecked) {
      return { applied: true, already: true, checked: before,
               role: input ? input.type : (proxy.getAttribute('role') || 'checkbox'),
               tag: (proxy || input).tagName.toLowerCase() };
    }
    if (scrollTo && proxy && proxy.scrollIntoView) {
      proxy.scrollIntoView({ behavior: 'instant', block: 'center' });
    }
    // Preferred path: click the visible proxy/label — native behaviour toggles
    // the associated input and fires the framework's handlers. For a radio we
    // can only set true; a click on an unchecked radio checks it.
    const clickTarget = (proxy && _rendered(proxy)) ? proxy : (input || proxy);
    try { clickTarget.click(); } catch (e) {}
    // Ensure the end-state even if the proxy click didn't forward (some
    // wrappers swallow the event): set the control + dispatch the sequence.
    if (readState() !== wantChecked) {
      if (input) {
        if (input.type === 'radio') {
          input.checked = true;
        } else {
          input.checked = wantChecked;
        }
        input.dispatchEvent(new Event('click', { bubbles: true }));
        input.dispatchEvent(new Event('input', { bubbles: true }));
        input.dispatchEvent(new Event('change', { bubbles: true }));
      } else if (proxy && proxy.setAttribute) {
        proxy.setAttribute('aria-checked', wantChecked ? 'true' : 'false');
        proxy.dispatchEvent(new Event('input', { bubbles: true }));
        proxy.dispatchEvent(new Event('change', { bubbles: true }));
      }
    }
    const after = readState();
    return {
      applied: after === wantChecked,
      checked: after, before,
      role: input ? input.type : (proxy.getAttribute('role') || 'checkbox'),
      tag: (proxy || input).tagName.toLowerCase(),
      ...(after === wantChecked ? {} : { error: 'state did not reach requested value',
                                         targetCode: TARGET.NOT_CHECKABLE }),
    };
  }

  async function _selectOptionAsync(selector, forwardTarget, optionText, exact, timeoutMs, ref, searchText) {
    const norm = (s) => String(s || '').replace(/\s+/g, ' ').trim();
    const start = _queryTarget(selector, ref) ||
      (forwardTarget && _deepQuery(forwardTarget));
    if (!start) return {
      selected: false,
      error: ref
        ? `Element ref "${ref}" is no longer in the document. Take a fresh browser_snapshot.`
        : `Element not found: ${selector}`,
      targetCode: ref ? TARGET.DETACHED : TARGET.NOT_FOUND,
    };

    // Native <select> fast path (incl. when the trigger IS a real select).
    const nativeSelect = start.tagName === 'SELECT' ? start
      : (start.closest && start.closest('select')) ||
        (start.querySelector && start.querySelector('select'));
    if (nativeSelect) {
      const wantedRaw = Array.isArray(optionText) ? optionText.map(String) : [String(optionText)];
      const wantedLower = wantedRaw.map(w => norm(w).toLowerCase());
      let matched = [];
      for (const o of nativeSelect.options) {
        const val = norm(o.value).toLowerCase();
        const txt = norm(o.text).toLowerCase();
        const hit = wantedLower.some(w => exact ? (val === w || txt === w) : (val === w || txt === w || txt.includes(w) || val.includes(w)));
        if (nativeSelect.multiple) {
          o.selected = hit;
          if (hit) matched.push(o);
        } else if (hit && matched.length === 0) {
          matched.push(o);
        }
      }
      if (!matched.length) {
        return {
          selected: false,
          error: `No option matches "${wantedRaw.join(', ')}"`,
          targetCode: TARGET.NOT_SELECTABLE,
          options: Array.from(nativeSelect.options).slice(0, 20).map(o => ({ value: o.value, text: norm(o.text) })),
        };
      }
      if (!nativeSelect.multiple) {
        nativeSelect.value = matched[0].value;
        matched[0].selected = true;
      }
      nativeSelect.dispatchEvent(new Event('input', { bubbles: true }));
      nativeSelect.dispatchEvent(new Event('change', { bubbles: true }));
      return {
        selected: true, native: true,
        value: matched[0].value,
        values: matched.map(o => o.value),
        text: norm(matched[0].text),
      };
    }

    const trigger = (forwardTarget && _deepQuery(forwardTarget)) || start;
    if (trigger.disabled || trigger.getAttribute('aria-disabled') === 'true' ||
        (trigger.closest && trigger.closest('[disabled],fieldset[disabled]'))) {
      return { selected: false, error: 'Select is disabled', targetCode: TARGET.DISABLED };
    }
    if (trigger.scrollIntoView) trigger.scrollIntoView({ behavior: 'instant', block: 'center' });

    const OPTION_SELECTOR =
      '[role="option"], [role="menuitem"], [role="menuitemradio"], [role="menuitemcheckbox"], ' +
      '[data-automation-id*="promptOption"], [data-automation-id*="menuItem"], ' +
      '[id*="-option-"], .Select-option, .select__option, ' +
      '.mtd-select-dropdown__item, .el-select-dropdown__item, .ant-select-item-option, ' +
      '.MuiMenuItem-root, .MuiAutocomplete-option, ' +
      '.el-select-dropdown li, .mtd-select-dropdown li, .ant-select-dropdown li, ' +
      '[class*="select"][class*="option"], [class*="dropdown"][class*="item"]';
    const visibleOptions = () => _deepQueryAll(OPTION_SELECTOR).filter(_rendered);

    const openDropdown = () => {
      const r = trigger.getBoundingClientRect();
      const x = r.left + r.width / 2, y = r.top + r.height / 2;
      for (const type of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) {
        const Ev = (type.startsWith('pointer') && typeof PointerEvent === 'function') ? PointerEvent : MouseEvent;
        trigger.dispatchEvent(new Ev(type, {
          bubbles: true, cancelable: true, view: window, clientX: x, clientY: y, button: 0 }));
      }
      try { trigger.click(); } catch (_) {}
      const inner = (trigger.tagName === 'INPUT' || trigger.tagName === 'TEXTAREA')
        ? trigger
        : (trigger.querySelector && trigger.querySelector('input'));
      if (inner) {
        try { inner.focus(); inner.click(); } catch (_) {}
        const query = searchText != null ? String(searchText) : '';
        if (query) {
          const proto = window.HTMLInputElement && window.HTMLInputElement.prototype;
          const setter = proto && Object.getOwnPropertyDescriptor(proto, 'value')?.set;
          if (setter) setter.call(inner, query);
          else inner.value = query;
          inner.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: query }));
          inner.dispatchEvent(new Event('change', { bubbles: true }));
        }
      }
    };

    const waitForOptions = () => new Promise((resolve) => {
      const initial = visibleOptions();
      if (initial.length) { resolve(initial); return; }
      let done = false;
      let obs = null;
      const finish = (list) => {
        if (done) return;
        done = true;
        if (obs) obs.disconnect();
        clearTimeout(timer);
        resolve(list);
      };
      obs = new MutationObserver(() => {
        const found = visibleOptions();
        if (found.length) finish(found);
      });
      obs.observe(document.documentElement || document, {
        childList: true, subtree: true, attributes: true,
      });
      const timer = setTimeout(() => finish(visibleOptions()), timeoutMs);
    });

    let options = visibleOptions();
    if (!options.length || searchText) {
      openDropdown();
      options = await waitForOptions();
    }
    if (!options.length) {
      return { selected: false, error: 'Dropdown did not open (no options became visible)',
               targetCode: TARGET.NOT_SELECTABLE,
               tag: trigger.tagName.toLowerCase() };
    }

    const wanted = norm(Array.isArray(optionText) ? optionText[0] : optionText).toLowerCase();
    const scored = options.map(o => {
      const t = norm(o.innerText || o.textContent || o.getAttribute('aria-label') || o.getAttribute('data-value')).toLowerCase();
      let s = 0;
      if (t === wanted) s = 100;
      else if (!exact && wanted && t.startsWith(wanted)) s = 75;
      else if (!exact && wanted && t.includes(wanted)) s = 60;
      else if (!exact && t && wanted.includes(t)) s = 40;
      return { s, o, t };
    }).filter(x => x.s > 0).sort((a, b) => b.s - a.s);

    if (!scored.length) {
      return { selected: false, error: `No visible option matches "${optionText}"`,
               targetCode: TARGET.NOT_SELECTABLE,
               options: options.slice(0, 15).map(o => norm(o.innerText || o.textContent)) };
    }
    const chosen = scored[0].o;
    if (chosen.scrollIntoView) chosen.scrollIntoView({ behavior: 'instant', block: 'nearest' });
    const r = chosen.getBoundingClientRect();
    const x = r.left + r.width / 2, y = r.top + r.height / 2;
    for (const type of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) {
      const Ev = (type.startsWith('pointer') && typeof PointerEvent === 'function') ? PointerEvent : MouseEvent;
      chosen.dispatchEvent(new Ev(type, {
        bubbles: true, cancelable: true, view: window, clientX: x, clientY: y, button: 0 }));
    }
    try { chosen.click(); } catch (_) {}
    return { selected: true, native: false, text: norm(chosen.innerText || chosen.textContent),
             matched: scored[0].t, optionsShown: options.length };
  }
  const operations = { _locateElement, _clickElement, _setChecked, _selectOptionAsync, _actionablePoint };
  if (!Object.hasOwn(operations, operation)) throw new Error('Unknown page interaction');
  return operations[operation](...args);
}

// MAIN-world: is this element perceivably rendered (has a box and is not
// display:none / visibility:hidden / fully transparent)? A hidden native
// <input> (MTD/Element/AntD custom control) fails this even though it is
// perfectly actionable via its styled wrapper.


// Walk up from a hidden checkable input to the visible control the user
// actually clicks: the styled wrapper (<label class="mtd-radio">,
// .el-checkbox, .ant-checkbox-wrapper, [role=radio/checkbox/switch]) or an
// explicit <label for=id>. Component-library-generic: matches ARIA roles,
// the <label> association, and common wrapper class families.




// Resolve any element (wrapper or hidden input) to the underlying checkable
// control. Returns {input, proxy} or null when nothing checkable is found.


// Classify a click target. Runs MAIN-world. Returns {ok:true,...} with the
// measured point + the element to use, or {error, targetCode, ...detail}.


// MAIN-world locator: scroll + element-center viewport coords + label bits.
// Shared by the CDP click/hover paths. Now forwards custom controls to their
// hidden input and classifies failures with the TARGET_* taxonomy.


async function _cdpLocate(tabId, selector, scrollTo, forwardTarget, ref) {
  // Run locator in ISOLATED world so ref resolution reads the isolated-world
  // registry directly with zero DOM attribute writes.
  const results = await chrome.scripting.executeScript({
    target: { tabId },
    func: _pageInteraction,
    args: ['_locateElement', [selector || null, scrollTo, forwardTarget || null, ref || null]],
  });
  const loc = results && results[0] && results[0].result;
  if (!loc) throw new Error('No result from locator script');
  return loc;
}

async function _cdpClick(tabId, selector, rightClick, scrollTo, forwardTarget, ref, opts = {}) {
  const loc = await _cdpLocate(tabId, selector, scrollTo, forwardTarget, ref);
  if (loc.error) return { clicked: false, error: loc.error, targetCode: loc.targetCode, obscuring: loc.obscuring };
  const button = opts.button || (rightClick ? 'right' : 'left');
  const buttons = button === 'right' ? 2 : (button === 'middle' ? 4 : 1);
  const clickCount = Math.max(1, Math.min(3, Number(opts.clickCount) || 1));
  const modifiers = Number(opts.modifiers) || 0;
  await _cdpRun(tabId, async (target) => {
    await chrome.debugger.sendCommand(target, 'Input.dispatchMouseEvent',
      { type: 'mouseMoved', x: loc.x, y: loc.y, modifiers });
    for (let c = 1; c <= clickCount; c += 1) {
      await chrome.debugger.sendCommand(target, 'Input.dispatchMouseEvent',
        { type: 'mousePressed', x: loc.x, y: loc.y, button, buttons, clickCount: c, modifiers });
      await new Promise(r => setTimeout(r, 25));
      await chrome.debugger.sendCommand(target, 'Input.dispatchMouseEvent',
        { type: 'mouseReleased', x: loc.x, y: loc.y, button, buttons: 0, clickCount: c, modifiers });
    }
  });
  return {
    clicked: true, rightClick: button === 'right', button, clickCount, trusted: true,
    tag: loc.tag, text: loc.text, forwarded: !!loc.forwarded,
    position: { x: Math.round(loc.x), y: Math.round(loc.y) },
  };
}

async function _cdpHover(tabId, selector, ref = null, point = null) {
  let x, y, tag = '', text = '';
  if (point && typeof point.x === 'number' && typeof point.y === 'number') {
    x = point.x;
    y = point.y;
  } else {
    const loc = await _cdpLocate(tabId, selector, true, null, ref);
    if (loc.error) return { hovered: false, error: loc.error, targetCode: loc.targetCode };
    ({ x, y, tag, text } = loc);
  }
  // A trusted mouseMoved sets CSS :hover — the synthetic event sequence
  // (mouseenter/mouseover/mousemove) provably cannot.
  await _cdpRun(tabId, (target) =>
    chrome.debugger.sendCommand(target, 'Input.dispatchMouseEvent',
      { type: 'mouseMoved', x, y }));
  return {
    hovered: true, trusted: true,
    tag, text,
    position: { x: Math.round(x), y: Math.round(y) },
  };
}

// CDP modifier bitmask: Alt=1, Ctrl=2, Meta=4, Shift=8.
const _CDP_MODIFIER_BITS = { Alt: 1, Control: 2, Meta: 4, Shift: 8 };

// Named (non-printable) keys → [code, windowsVirtualKeyCode, text?].
const _CDP_NAMED_KEYS = {
  Enter: ['Enter', 13, '\r'], Escape: ['Escape', 27], Tab: ['Tab', 9],
  Backspace: ['Backspace', 8], Delete: ['Delete', 46],
  ArrowUp: ['ArrowUp', 38], ArrowDown: ['ArrowDown', 40],
  ArrowLeft: ['ArrowLeft', 37], ArrowRight: ['ArrowRight', 39],
  Home: ['Home', 36], End: ['End', 35],
  PageUp: ['PageUp', 33], PageDown: ['PageDown', 34],
  F1: ['F1', 112], F2: ['F2', 113], F3: ['F3', 114], F4: ['F4', 115],
  F5: ['F5', 116], F6: ['F6', 117], F7: ['F7', 118], F8: ['F8', 119],
  F9: ['F9', 120], F10: ['F10', 121], F11: ['F11', 122], F12: ['F12', 123],
  ' ': ['Space', 32, ' '],
};

// Parse "Ctrl+Shift+P" / "Enter" / "a" into a CDP key descriptor + bitmask.
function _cdpKeyDescriptor(keys) {
  const parts = String(keys).split('+');
  let mainKey = parts.pop();
  const aliases = { Return: 'Enter', Esc: 'Escape', Space: ' ' };
  mainKey = aliases[mainKey] || mainKey;

  let modifiers = 0;
  for (const part of parts) {
    if (/^(ctrl|control)$/i.test(part)) modifiers |= _CDP_MODIFIER_BITS.Control;
    else if (/^alt$/i.test(part)) modifiers |= _CDP_MODIFIER_BITS.Alt;
    else if (/^shift$/i.test(part)) modifiers |= _CDP_MODIFIER_BITS.Shift;
    else if (/^(meta|cmd|command)$/i.test(part)) modifiers |= _CDP_MODIFIER_BITS.Meta;
  }

  let descriptor;
  if (mainKey.length === 1) {
    const upper = mainKey.toUpperCase();
    const isLetter = upper >= 'A' && upper <= 'Z';
    const isDigit = mainKey >= '0' && mainKey <= '9';
    descriptor = {
      key: mainKey,
      code: isLetter ? 'Key' + upper : (isDigit ? 'Digit' + mainKey : ''),
      vk: (isLetter || isDigit) ? upper.charCodeAt(0) : 0,
      text: (modifiers & _CDP_MODIFIER_BITS.Shift) && isLetter ? upper : mainKey,
    };
  } else if (_CDP_NAMED_KEYS[mainKey]) {
    const [code, vk, text] = _CDP_NAMED_KEYS[mainKey];
    descriptor = { key: mainKey, code, vk, text };
  } else {
    descriptor = { key: mainKey, code: '', vk: 0, text: undefined };
  }
  // A text payload is only a character when no command modifier rides along —
  // Ctrl+S must NOT type "s" into the page.
  if (modifiers & (_CDP_MODIFIER_BITS.Alt | _CDP_MODIFIER_BITS.Control | _CDP_MODIFIER_BITS.Meta)) {
    descriptor.text = undefined;
  }
  return { descriptor, modifiers };
}

async function _cdpKeyboard(tabId, keys, selector, ref = null) {
  if (selector || ref) {
    // Trusted key events go to the focused element — focus the target first
    // (piercing Shadow DOM and isolated-world ref registry).
    const results = await chrome.scripting.executeScript({
      target: { tabId },
      func: (sel, targetRef) => {
        const deepQuery = (rawSel, root = document) => {
          if (!rawSel) return null;
          const raw = String(rawSel).trim();
          if (!raw) return null;
          if (raw.includes('>>>')) {
            const parts = raw.split('>>>').map(s => s.trim()).filter(Boolean);
            let cur = root;
            for (let i = 0; i < parts.length; i++) {
              if (!cur) return null;
              const hit = deepQuery(parts[i], cur);
              if (!hit) return null;
              cur = (i < parts.length - 1 && hit.shadowRoot) ? hit.shadowRoot : hit;
            }
            return cur;
          }
          try {
            const direct = root.querySelector(raw);
            if (direct) return direct;
          } catch (_) { return null; }
          const q = [root];
          const visited = new Set([root]);
          let shadows = 0;
          while (q.length && shadows < 256) {
            const sc = q.shift();
            for (const n of (sc.querySelectorAll ? sc.querySelectorAll('*') : [])) {
              if (n.shadowRoot && !visited.has(n.shadowRoot)) {
                visited.add(n.shadowRoot);
                shadows += 1;
                try { const hit = n.shadowRoot.querySelector(raw); if (hit) return hit; } catch (_) {}
                q.push(n.shadowRoot);
              }
            }
          }
          return null;
        };
        let el = null;
        if (targetRef) {
          const reg = document[Symbol.for('tofu.pageRefRegistry')];
          const entry = reg && reg.byRef ? reg.byRef.get(targetRef) : null;
          const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
          if (resolved && resolved.isConnected !== false) el = resolved;
        }
        if (!el && sel) el = deepQuery(sel);
        if (!el) return { error: `Element not found: ${targetRef || sel}` };
        el.focus();
        return { ok: true, tag: el.tagName.toLowerCase() };
      },
      args: [selector || null, ref || null],
    });
    const r = results && results[0] && results[0].result;
    if (!r) throw new Error('No result from focus script');
    if (r.error) return { success: false, error: r.error };
  }
  const { descriptor, modifiers } = _cdpKeyDescriptor(keys);
  await _cdpRun(tabId, async (target) => {
    const base = {
      key: descriptor.key,
      code: descriptor.code,
      windowsVirtualKeyCode: descriptor.vk,
      modifiers,
    };
    await chrome.debugger.sendCommand(target, 'Input.dispatchKeyEvent',
      descriptor.text !== undefined
        ? { type: 'keyDown', text: descriptor.text, ...base }
        : { type: 'rawKeyDown', ...base });
    await chrome.debugger.sendCommand(target, 'Input.dispatchKeyEvent',
      { type: 'keyUp', ...base });
  });
  return { success: true, keys, trusted: true, target: ref || selector || 'activeElement' };
}

// ══════════════════════════════════════════
//  Click Element
// ══════════════════════════════════════════

async function cmdClickElement(params) {
  const tabId = params.tabId;
  if (tabId == null) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  if (!params.selector && !params.ref) {
    throw _tofuError('No selector or ref specified', 'precheck', { code: 'missing_target' });
  }

  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch (e) {
    throw _tofuError(`Tab ${tabId} not found: ${e.message}`, 'precheck', { code: 'tab_not_found' });
  }

  if (tab.url && isProtectedUrl(tab.url)) {
    throw _tofuError(`Cannot interact with protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  }
  if (_isOwnServerTab(tab)) {
    throw _tofuError('Cannot interact with the Tofu client tab', 'precheck', { code: 'own_server_tab_protected' });
  }
  await _assertExpectedDomain(params, tab);

  const forwardTarget = params.forwardTarget || null;
  // CDP coordinates are top-frame coordinates. For an explicitly targeted
  // iframe use frame-scoped script injection; otherwise preserve trusted CDP
  // input for the common top-frame path.
  if (params.frameId == null) {
    try {
      return await _cdpClick(tabId, params.selector || null,
                             params.rightClick || false, params.scrollTo !== false,
                             forwardTarget, params.ref || null, {
                               button: params.button,
                               clickCount: params.clickCount,
                               modifiers: params.modifiers,
                             });
    } catch (err) {
      console.warn('[Bridge] CDP click failed, falling back to synthetic events:',
                   err && err.message);
    }
  }

  // When a ref is provided, run directly in ISOLATED world against the
  // ref registry without a lossy MAIN-world CSS selector round-trip.
  const useIsolatedRef = !!params.ref;
  const targetSelector = useIsolatedRef ? null : String(params.selector);
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    ...(useIsolatedRef ? {} : { world: 'MAIN' }),
    func: _pageInteraction,
    args: ['_clickElement', [targetSelector, params.rightClick || false, params.scrollTo !== false,
           forwardTarget, params.ref || null]],
  });

  if (results && results[0] && results[0].result) {
    const r = results[0].result;
    if (r.clicked) {
      r.trusted = false;
      r.fallbackReason = 'CDP attach/dispatch failed — synthetic events';
    }
    return r;
  }
  return { clicked: false, error: 'No result from script' };
}



// ══════════════════════════════════════════
//  Hover Element (Playwright-style hover)
// ══════════════════════════════════════════

async function cmdHoverElement(params) {
  const tabId = params.tabId;
  if (tabId == null) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  const hasPoint = typeof params.x === 'number' && typeof params.y === 'number';
  if (!params.selector && !params.ref && !hasPoint) {
    throw _tofuError('selector, ref, or (x, y) is required', 'precheck', { code: 'missing_target' });
  }

  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch (e) {
    throw _tofuError(`Tab ${tabId} not found: ${e.message}`, 'precheck', { code: 'tab_not_found' });
  }

  if (tab.url && isProtectedUrl(tab.url)) {
    throw _tofuError(`Cannot interact with protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  }
  await _assertExpectedDomain(params, tab);

  if (params.frameId == null) {
    try {
      const value = await _cdpHover(tabId, params.selector || null, params.ref || null, hasPoint ? { x: params.x, y: params.y } : null);
      return { value, page: await cmdPageState(params) };
    } catch (err) {
      console.warn('[Bridge] CDP hover failed, falling back to synthetic events:',
                   err && err.message);
    }
  }

  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    func: _hoverElement,
    args: [params.selector || null, params.ref || null, hasPoint ? params.x : null, hasPoint ? params.y : null],
  });

  if (results && results[0] && results[0].result) {
    const r = results[0].result;
    if (r.hovered) {
      r.trusted = false;
      r.fallbackReason = 'CDP attach/dispatch failed — synthetic events (CSS :hover NOT set)';
    }
    return { value: r, page: await cmdPageState(params) };
  }
  return { value: { hovered: false, error: 'No result from script' }, page: await cmdPageState(params) };
}

function _hoverElement(selector, ref, px, py) {
  const deepQuery = (rawSel, root = document) => {
    if (!rawSel) return null;
    const raw = String(rawSel).trim();
    if (!raw) return null;
    if (raw.includes('>>>')) {
      const parts = raw.split('>>>').map(s => s.trim()).filter(Boolean);
      let cur = root;
      for (let i = 0; i < parts.length; i++) {
        if (!cur) return null;
        const hit = deepQuery(parts[i], cur);
        if (!hit) return null;
        cur = (i < parts.length - 1 && hit.shadowRoot) ? hit.shadowRoot : hit;
      }
      return cur;
    }
    try {
      const direct = root.querySelector(raw);
      if (direct) return direct;
    } catch (_) { return null; }
    const queue = [root];
    const visited = new Set([root]);
    let shadows = 0;
    while (queue.length && shadows < 256) {
      const sc = queue.shift();
      for (const n of (sc.querySelectorAll ? sc.querySelectorAll('*') : [])) {
        if (n.shadowRoot && !visited.has(n.shadowRoot)) {
          visited.add(n.shadowRoot);
          shadows += 1;
          try { const hit = n.shadowRoot.querySelector(raw); if (hit) return hit; } catch (_) {}
          queue.push(n.shadowRoot);
        }
      }
    }
    return null;
  };
  const deepElementFromPoint = (x, y) => {
    let root = document;
    let hit = null;
    const seen = new Set();
    for (let d = 0; d < 32 && root && typeof root.elementFromPoint === 'function'; d++) {
      const next = root.elementFromPoint(x, y);
      if (!next || next === hit || seen.has(next)) break;
      seen.add(next);
      hit = next;
      if (hit.shadowRoot && typeof hit.shadowRoot.elementFromPoint === 'function') {
        root = hit.shadowRoot;
      } else break;
    }
    return hit;
  };
  let el = null;
  if (ref) {
    const reg = document[Symbol.for('tofu.pageRefRegistry')];
    const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
    const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
    if (resolved && resolved.isConnected !== false) el = resolved;
  } else if (selector) {
    el = deepQuery(selector);
  } else if (typeof px === 'number' && typeof py === 'number') {
    el = deepElementFromPoint(px, py);
  }
  if (!el) return { hovered: false, error: `Element not found: ${ref || selector || `(${px},${py})`}`, targetCode: ref ? 'TARGET_DETACHED' : 'TARGET_NOT_FOUND' };

  if (typeof el.scrollIntoView === 'function') el.scrollIntoView({ behavior: 'instant', block: 'center' });
  const rect = el.getBoundingClientRect();
  const x = typeof px === 'number' ? px : (rect.left + rect.width / 2);
  const y = typeof py === 'number' ? py : (rect.top + rect.height / 2);

  for (const eventType of ['pointerover', 'pointerenter', 'mouseenter', 'mouseover', 'mousemove']) {
    const Ev = (eventType.startsWith('pointer') && typeof PointerEvent === 'function') ? PointerEvent : MouseEvent;
    el.dispatchEvent(new Ev(eventType, {
      bubbles: true, cancelable: true, view: window,
      clientX: x, clientY: y, button: 0,
    }));
  }

  return {
    hovered: true,
    tag: el.tagName ? el.tagName.toLowerCase() : '',
    text: (el.innerText || '').trim().substring(0, 100),
    position: { x: Math.round(x), y: Math.round(y) },
  };
}

// ══════════════════════════════════════════
//  Keyboard Input (Playwright/Selenium-style)
// ══════════════════════════════════════════

async function cmdKeyboardInput(params) {
  const tabId = params.tabId;
  if (tabId == null) throw new Error('No tabId specified');

  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch (e) {
    throw new Error(`Tab ${tabId} not found: ${e.message}`);
  }

  if (tab.url && isProtectedUrl(tab.url)) {
    throw new Error(`Cannot interact with protected page: ${tab.url}`);
  }
  if (_isOwnServerTab(tab)) {
    throw _tofuError('Cannot interact with the Tofu client tab', 'precheck', { code: 'own_server_tab_protected' });
  }
  await _assertExpectedDomain(params, tab);

  if (params.frameId == null) {
    try {
      return await _cdpKeyboard(tabId, params.keys, params.selector || null, params.ref || null);
    } catch (err) {
      console.warn('[Bridge] CDP keyboard failed, falling back to synthetic events:',
                   err && err.message);
    }
  }

  const useIsolatedRef = !!params.ref;
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    ...(useIsolatedRef ? {} : { world: 'MAIN' }),
    func: _keyboardInput,
    args: [params.keys, useIsolatedRef ? null : (params.selector || null), params.ref || null],
  });

  if (results && results[0] && results[0].result) {
    const r = results[0].result;
    if (r.success) {
      r.trusted = false;
      r.fallbackReason = 'CDP attach/dispatch failed — synthetic events';
    }
    return r;
  }
  return { success: false, error: 'No result from script' };
}

function _keyboardInput(keys, selector, ref) {
  const deepQuery = (rawSel, root = document) => {
    if (!rawSel) return null;
    const raw = String(rawSel).trim();
    if (!raw) return null;
    if (raw.includes('>>>')) {
      const parts = raw.split('>>>').map(s => s.trim()).filter(Boolean);
      let cur = root;
      for (let i = 0; i < parts.length; i++) {
        if (!cur) return null;
        const hit = deepQuery(parts[i], cur);
        if (!hit) return null;
        cur = (i < parts.length - 1 && hit.shadowRoot) ? hit.shadowRoot : hit;
      }
      return cur;
    }
    try {
      const direct = root.querySelector(raw);
      if (direct) return direct;
    } catch (_) { return null; }
    const q = [root];
    const visited = new Set([root]);
    let shadows = 0;
    while (q.length && shadows < 256) {
      const sc = q.shift();
      for (const n of (sc.querySelectorAll ? sc.querySelectorAll('*') : [])) {
        if (n.shadowRoot && !visited.has(n.shadowRoot)) {
          visited.add(n.shadowRoot);
          shadows += 1;
          try { const hit = n.shadowRoot.querySelector(raw); if (hit) return hit; } catch (_) {}
          q.push(n.shadowRoot);
        }
      }
    }
    return null;
  };
  const deepActive = () => {
    let el = document.activeElement;
    let guard = 0;
    while (el && el.shadowRoot && el.shadowRoot.activeElement && guard++ < 32) {
      el = el.shadowRoot.activeElement;
    }
    return el;
  };

  // Key mapping for special keys
  const keyMap = {
    'Enter': 'Enter', 'Return': 'Enter',
    'Escape': 'Escape', 'Esc': 'Escape',
    'Tab': 'Tab', 'Backspace': 'Backspace',
    'Delete': 'Delete', 'ArrowUp': 'ArrowUp',
    'ArrowDown': 'ArrowDown', 'ArrowLeft': 'ArrowLeft',
    'ArrowRight': 'ArrowRight', 'Home': 'Home',
    'End': 'End', 'PageUp': 'PageUp', 'PageDown': 'PageDown',
    'F1': 'F1', 'F2': 'F2', 'F3': 'F3', 'F4': 'F4',
    'F5': 'F5', 'F6': 'F6', 'F7': 'F7', 'F8': 'F8',
    'F9': 'F9', 'F10': 'F10', 'F11': 'F11', 'F12': 'F12',
  };

  // Parse modifier keys
  const modifiers = [];
  if (keys.includes('Ctrl') || keys.includes('Control')) modifiers.push('Control');
  if (keys.includes('Alt')) modifiers.push('Alt');
  if (keys.includes('Shift')) modifiers.push('Shift');
  if (keys.includes('Meta') || keys.includes('Command') || keys.includes('Cmd')) modifiers.push('Meta');

  // Find target element (piercing Shadow DOM and ref registry)
  let target = null;
  if (ref) {
    const reg = document[Symbol.for('tofu.pageRefRegistry')];
    const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
    const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
    if (resolved && resolved.isConnected !== false) target = resolved;
  }
  if (!target) target = selector ? deepQuery(selector) : deepActive();
  if (!target) target = document.body;

  target.focus();

  // Extract main key (last part if using + notation like "Ctrl+S")
  let mainKey = keys.split('+').pop();
  mainKey = keyMap[mainKey] || mainKey;

  // Dispatch keydown with modifiers
  const keyDownEvent = new KeyboardEvent('keydown', {
    bubbles: true, cancelable: true, view: window,
    key: mainKey,
    ctrlKey: modifiers.includes('Control'),
    altKey: modifiers.includes('Alt'),
    shiftKey: modifiers.includes('Shift'),
    metaKey: modifiers.includes('Meta'),
  });
  target.dispatchEvent(keyDownEvent);

  // Dispatch keyup
  const keyUpEvent = new KeyboardEvent('keyup', {
    bubbles: true, cancelable: true, view: window,
    key: mainKey,
    ctrlKey: modifiers.includes('Control'),
    altKey: modifiers.includes('Alt'),
    shiftKey: modifiers.includes('Shift'),
    metaKey: modifiers.includes('Meta'),
  });
  target.dispatchEvent(keyUpEvent);

  // For Enter key, also trigger click on focused button
  if (mainKey === 'Enter' && (target.tagName === 'BUTTON' || target.role === 'button')) {
    target.click();
  }

  return {
    success: true,
    keys: keys,
    target: selector || 'activeElement',
    tagName: target.tagName.toLowerCase(),
  };
}

// ══════════════════════════════════════════
//  Wait For Element (Selenium-style explicit wait)
// ══════════════════════════════════════════

async function cmdWaitForElement(params) {
  const tabId = params.tabId;
  if (tabId == null) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  const condition = String(params.condition || (params.text ? 'text_present' : (params.urlContains ? 'url_contains' : 'present'))).toLowerCase();
  const allowedConditions = new Set([
    'present', 'attached', 'visible', 'hidden', 'detached', 'clickable',
    'text_present', 'url_contains', 'network_idle',
  ]);
  if (!allowedConditions.has(condition)) {
    throw _tofuError(`Invalid wait condition: ${condition}`, 'precheck', { code: 'invalid_condition' });
  }
  const needsTarget = !['text_present', 'url_contains', 'network_idle'].includes(condition);
  if (needsTarget && !params.selector && !params.ref && params.time == null) {
    throw _tofuError('Either selector, ref, text, urlContains, condition=network_idle, or time must be specified', 'precheck', { code: 'missing_wait_target' });
  }

  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch (e) {
    throw _tofuError(`Tab ${tabId} not found: ${e.message}`, 'precheck', { code: 'tab_not_found' });
  }
  if (tab.url && isProtectedUrl(tab.url)) {
    throw _tofuError(`Cannot interact with protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  }
  await _assertExpectedDomain(params, tab);

  // Time-only wait: never query the DOM with a null selector.
  if (needsTarget && !params.selector && !params.ref && params.time != null) {
    const waitMs = Math.max(0, Math.min(60000, Number(params.time) * 1000));
    await new Promise(resolve => setTimeout(resolve, waitMs));
    return { found: true, waited: waitMs, reason: 'time_elapsed' };
  }

  const timeout = Math.max(100, Math.min(60000, Number(params.timeout) || 5000));
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    awaitPromise: true,
    func: _waitConditionInPage,
    args: [
      params.selector || null,
      condition,
      params.ref || null,
      params.text != null ? String(params.text) : null,
      params.urlContains != null ? String(params.urlContains) : null,
      timeout,
    ],
  });
  const result = results && results[0] && results[0].result;
  if (result) return result;
  return {
    found: false,
    selector: params.selector || null,
    ref: params.ref || null,
    condition,
    timeout,
    error: `Condition '${condition}' not satisfied within ${timeout}ms`,
  };
}

function _waitConditionInPage(selector, condition, ref, textNeedle, urlNeedle, timeoutMs) {
  return new Promise((resolve) => {
    const start = Date.now();
    const deepQuery = (sel) => {
      if (!sel) return null;
      const raw = String(sel).trim();
      if (raw.includes('>>>')) {
        const parts = raw.split('>>>').map(s => s.trim()).filter(Boolean);
        let cur = document;
        for (let i = 0; i < parts.length; i++) {
          if (!cur) return null;
          let hit = null;
          try { hit = cur.querySelector(parts[i]); } catch (_) {}
          if (!hit) return null;
          cur = (i < parts.length - 1 && hit.shadowRoot) ? hit.shadowRoot : hit;
        }
        return cur;
      }
      try {
        const direct = document.querySelector(raw);
        if (direct) return direct;
      } catch (_) { return null; }
      const q = [document];
      let shadows = 0;
      while (q.length && shadows < 256) {
        const sc = q.shift();
        for (const n of sc.querySelectorAll('*')) {
          if (n.shadowRoot) {
            shadows += 1;
            try {
              const hit = n.shadowRoot.querySelector(raw);
              if (hit) return hit;
            } catch (_) {}
            q.push(n.shadowRoot);
          }
        }
      }
      return null;
    };
    const findEl = () => {
      if (ref) {
        const reg = document[Symbol.for('tofu.pageRefRegistry')];
        const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
        const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
        if (resolved && resolved.isConnected !== false) return resolved;
        const escaped = String(ref).replace(/\\/g, '\\\\').replace(/"/g, '\\"');
        return deepQuery(`[data-tofu-ref="${escaped}"]`);
      }
      return selector ? deepQuery(selector) : null;
    };
    const isVisible = (el) => {
      if (!el || el.isConnected === false) return false;
      const rect = el.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return false;
      const style = window.getComputedStyle(el);
      return style.display !== 'none' && style.visibility !== 'hidden' &&
        style.visibility !== 'collapse' && style.opacity !== '0';
    };
    const allText = () => {
      let out = (document.body && (document.body.innerText || document.body.textContent)) || '';
      const q = [document];
      let shadows = 0;
      while (q.length && shadows < 128) {
        const sc = q.shift();
        for (const n of sc.querySelectorAll('*')) {
          if (n.shadowRoot) {
            shadows += 1;
            out += '\n' + (n.shadowRoot.textContent || '');
            q.push(n.shadowRoot);
          }
        }
      }
      return out;
    };
    const evaluate = () => {
      if (condition === 'url_contains') {
        const ok = !!urlNeedle && location.href.includes(urlNeedle);
        return ok ? { found: true, condition, url: location.href, waited: Date.now() - start } : null;
      }
      if (condition === 'text_present') {
        const needle = String(textNeedle || '').trim().toLowerCase();
        const ok = !!needle && allText().toLowerCase().includes(needle);
        return ok ? { found: true, condition, text: textNeedle, waited: Date.now() - start } : null;
      }
      const el = findEl();
      const attached = !!(el && el.isConnected !== false);
      if (!attached) {
        if (condition === 'detached' || condition === 'hidden') {
          return { found: true, selector, ref, condition, attached: false, visible: false, waited: Date.now() - start };
        }
        return null;
      }
      const visible = isVisible(el);
      if (condition === 'detached') return null;
      if (condition === 'hidden') return !visible ? { found: true, selector, ref, condition, attached: true, visible: false, waited: Date.now() - start } : null;
      if (condition === 'present' || condition === 'attached') return { found: true, selector, ref, condition, attached: true, visible, waited: Date.now() - start };
      if (condition === 'visible') return visible ? { found: true, selector, ref, condition, attached: true, visible: true, waited: Date.now() - start } : null;
      if (condition === 'clickable') {
        const style = window.getComputedStyle(el);
        const ok = visible && style.pointerEvents !== 'none' && !el.disabled &&
          el.getAttribute('aria-disabled') !== 'true' && !(el.closest && el.closest('[disabled],fieldset[disabled]'));
        return ok ? { found: true, selector, ref, condition, attached: true, visible: true, clickable: true, waited: Date.now() - start } : null;
      }
      return null;
    };

    if (condition === 'network_idle') {
      // Wait for DOM mutation quiescence (no mutations for 400ms after readyState complete).
      let done = false;
      let quietTimer = null;
      let obs = null;
      const finish = (found) => {
        if (done) return;
        done = true;
        if (obs) obs.disconnect();
        clearTimeout(quietTimer);
        clearTimeout(hardTimer);
        resolve({ found, condition, waited: Date.now() - start, readyState: document.readyState });
      };
      const armQuiet = () => {
        clearTimeout(quietTimer);
        if (document.readyState === 'complete') {
          quietTimer = setTimeout(() => finish(true), 400);
        }
      };
      obs = new MutationObserver(() => armQuiet());
      obs.observe(document.documentElement || document, { childList: true, subtree: true, attributes: true });
      window.addEventListener('load', armQuiet, { once: true });
      const hardTimer = setTimeout(() => finish(document.readyState === 'complete'), timeoutMs);
      armQuiet();
      return;
    }

    const immediate = evaluate();
    if (immediate) { resolve(immediate); return; }

    let done = false;
    let obs = null;
    let urlInterval = null;
    const finish = (res) => {
      if (done) return;
      done = true;
      if (obs) obs.disconnect();
      if (urlInterval) clearInterval(urlInterval);
      clearTimeout(timer);
      resolve(res || {
        found: false, selector, ref, condition, timeout: timeoutMs,
        waited: Date.now() - start,
        error: `Condition '${condition}' not satisfied within ${timeoutMs}ms`,
      });
    };
    obs = new MutationObserver(() => {
      const hit = evaluate();
      if (hit) finish(hit);
    });
    obs.observe(document.documentElement || document, {
      childList: true, subtree: true, attributes: true, characterData: true,
    });
    // Also observe already-open shadow roots so Shadow DOM mutations wake immediately.
    const q = [document];
    let shadows = 0;
    while (q.length && shadows < 128) {
      const sc = q.shift();
      for (const n of sc.querySelectorAll('*')) {
        if (n.shadowRoot) {
          shadows += 1;
          try { obs.observe(n.shadowRoot, { childList: true, subtree: true, attributes: true, characterData: true }); } catch (_) {}
          q.push(n.shadowRoot);
        }
      }
    }
    if (condition === 'url_contains') {
      urlInterval = setInterval(() => {
        const hit = evaluate();
        if (hit) finish(hit);
      }, 150);
    }
    const timer = setTimeout(() => finish(evaluate()), timeoutMs);
  });
}

// ══════════════════════════════════════════
//  Type Text (dedicated text input — more reliable than keyboard_input for forms)
// ══════════════════════════════════════════

async function cmdTypeText(params) {
  const tabId = params.tabId;
  if (tabId == null) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  if (!params.selector && !params.ref) {
    throw _tofuError(
      params.index != null
        ? 'selector or ref is required (numeric index is not supported for type_text)'
        : 'No selector or ref specified',
      'precheck',
      { code: 'missing_target' },
    );
  }
  if (params.text == null) {
    throw _tofuError('No text specified', 'precheck', { code: 'missing_text' });
  }

  let tab;
  try { tab = await chrome.tabs.get(tabId); } catch (e) { throw _tofuError(`Tab ${tabId} not found: ${e.message}`, 'precheck', { code: 'tab_not_found' }); }
  if (tab.url && isProtectedUrl(tab.url)) throw _tofuError(`Cannot interact with protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  if (_isOwnServerTab(tab)) throw _tofuError('Cannot interact with the Tofu client tab', 'precheck', { code: 'own_server_tab_protected' });
  await _assertExpectedDomain(params, tab);

  const useIsolatedRef = !!params.ref;
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    ...(useIsolatedRef ? {} : { world: 'MAIN' }),
    func: _typeText,
    args: [useIsolatedRef ? null : (params.selector || null), String(params.text), params.clearFirst !== false, params.pressEnter || false, params.ref || null],
  });

  if (results && results[0] && results[0].result) return results[0].result;
  return { success: false, error: 'No result from script' };
}

function _typeText(selector, text, clearFirst, pressEnter, ref) {
  const deepQuery = (rawSel, root = document) => {
    if (!rawSel) return null;
    const raw = String(rawSel).trim();
    if (!raw) return null;
    if (raw.includes('>>>')) {
      const parts = raw.split('>>>').map(s => s.trim()).filter(Boolean);
      let cur = root;
      for (let i = 0; i < parts.length; i++) {
        if (!cur) return null;
        const hit = deepQuery(parts[i], cur);
        if (!hit) return null;
        cur = (i < parts.length - 1 && hit.shadowRoot) ? hit.shadowRoot : hit;
      }
      return cur;
    }
    try {
      const direct = root.querySelector(raw);
      if (direct) return direct;
    } catch (_) { return null; }
    const q = [root];
    const visited = new Set([root]);
    let shadows = 0;
    while (q.length && shadows < 256) {
      const sc = q.shift();
      for (const n of (sc.querySelectorAll ? sc.querySelectorAll('*') : [])) {
        if (n.shadowRoot && !visited.has(n.shadowRoot)) {
          visited.add(n.shadowRoot);
          shadows += 1;
          try { const hit = n.shadowRoot.querySelector(raw); if (hit) return hit; } catch (_) {}
          q.push(n.shadowRoot);
        }
      }
    }
    return null;
  };
  let el = null;
  if (ref) {
    const reg = document[Symbol.for('tofu.pageRefRegistry')];
    const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
    const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
    if (resolved && resolved.isConnected !== false) el = resolved;
  } else if (selector) {
    el = deepQuery(selector);
  } else {
    el = document.activeElement;
    let guard = 0;
    while (el && el.shadowRoot && el.shadowRoot.activeElement && guard++ < 32) {
      el = el.shadowRoot.activeElement;
    }
  }
  if (!el) return { success: false, error: `Element not found: ${ref || selector}` };

  // Scroll into view and focus
  el.scrollIntoView({ behavior: 'instant', block: 'center' });
  el.focus();

  // Clear existing value
  if (clearFirst) {
    // Select all + delete for maximum compatibility
    el.value = '';
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
  }

  // Type character by character for frameworks that listen to individual keystrokes
  // But set .value directly first for reliability
  const nativePrototype = el.tagName === 'TEXTAREA'
    ? window.HTMLTextAreaElement.prototype
    : el.tagName === 'INPUT' ? window.HTMLInputElement.prototype : null;
  const nativeInputValueSetter = nativePrototype
    ? Object.getOwnPropertyDescriptor(nativePrototype, 'value')?.set : null;

  if (nativeInputValueSetter) {
    nativeInputValueSetter.call(el, text);
  } else {
    el.value = text;
  }

  // Dispatch the full event sequence that React/Vue/Angular listen to
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
  el.dispatchEvent(new KeyboardEvent('keyup', { bubbles: true, key: text.slice(-1) || '' }));

  // Optionally press Enter after typing
  if (pressEnter) {
    el.dispatchEvent(new KeyboardEvent('keydown', { bubbles: true, key: 'Enter', keyCode: 13 }));
    el.dispatchEvent(new KeyboardEvent('keyup', { bubbles: true, key: 'Enter', keyCode: 13 }));
    // Also try form submission
    const form = el.closest('form');
    if (form) { try { form.requestSubmit(); } catch(e) { try { form.submit(); } catch(e2) {} } }
  }

  return {
    success: true,
    typed: text,
    selector: selector || '(activeElement)',
    tag: el.tagName.toLowerCase(),
    name: el.name || '',
    newValue: el.value?.substring(0, 100) || '',
  };
}

// ══════════════════════════════════════════
//  Set Checked (radio / checkbox / switch)  — v5.7.0
// ══════════════════════════════════════════
//
// A semantic setter, not a blind click: it resolves the underlying checkable
// (even when the page only hands us a styled wrapper), applies the requested
// end-state, and verifies. Component-library-generic: it toggles the real
// <input> (or the ARIA control's aria-checked), dispatches the full event
// sequence frameworks listen to, and falls back to clicking the visible
// proxy/label so native behaviour runs too.

async function cmdSetChecked(params) {
  const tabId = params.tabId;
  if (tabId == null) throw new Error('No tabId specified');
  if (!params.selector && !params.ref) throw new Error('No selector specified');
  let tab;
  try { tab = await chrome.tabs.get(tabId); } catch (e) { throw new Error(`Tab ${tabId} not found: ${e.message}`); }
  if (tab.url && isProtectedUrl(tab.url)) throw new Error(`Cannot interact with protected page: ${tab.url}`);
  if (_isOwnServerTab(tab)) throw _tofuError('Cannot interact with the Tofu client tab', 'precheck', { code: 'own_server_tab_protected' });
  await _assertExpectedDomain(params, tab);
  const useIsolatedRef = !!params.ref;
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    ...(useIsolatedRef ? {} : { world: 'MAIN' }),
    func: _pageInteraction,
    args: ['_setChecked', [useIsolatedRef ? null : params.selector, params.forwardTarget || null,
           params.checked !== false, params.scrollTo !== false, params.ref || null]],
  });
  const r = results && results[0] && results[0].result;
  return r || { checked: false, applied: false, error: 'No result from script' };
}



// ══════════════════════════════════════════
//  Select Option (custom dropdown)  — v5.7.0
// ══════════════════════════════════════════
//
// YourProvider MTD / Element-UI / Ant Design selects are NOT native <select>:
// they render a trigger (combobox) that opens a floating listbox. Native
// <select> is handled too. The generic two-step: open the trigger, poll for
// a visible option whose text matches, click it. Runs MAIN-world with its
// own async polling so one bridge call completes the whole interaction.

async function cmdSelectOption(params) {
  const tabId = params.tabId;
  if (tabId == null) throw new Error('No tabId specified');
  if (!params.selector && !params.ref) throw new Error('No selector specified');
  if (params.option == null && params.optionText == null) {
    throw new Error('No option specified');
  }
  let tab;
  try { tab = await chrome.tabs.get(tabId); } catch (e) { throw new Error(`Tab ${tabId} not found: ${e.message}`); }
  if (tab.url && isProtectedUrl(tab.url)) throw new Error(`Cannot interact with protected page: ${tab.url}`);
  if (_isOwnServerTab(tab)) throw _tofuError('Cannot interact with the Tofu client tab', 'precheck', { code: 'own_server_tab_protected' });
  await _assertExpectedDomain(params, tab);
  const timeoutMs = Math.max(500, Math.min(10000, Number(params.timeoutMs) || 3000));
  const useIsolatedRef = !!params.ref;
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    ...(useIsolatedRef ? {} : { world: 'MAIN' }),
    awaitPromise: true,
    func: _pageInteraction,
    args: ['_selectOptionAsync', [useIsolatedRef ? null : params.selector, params.forwardTarget || null,
           String(params.option != null ? params.option : params.optionText),
           params.exact !== false, timeoutMs, params.ref || null]],
  });
  const r = results && results[0] && results[0].result;
  return r || { selected: false, error: 'No result from script' };
}

// Async because it polls for the dropdown to open. Injected via
// chrome.scripting with awaitPromise.


// ══════════════════════════════════════════
//  Scroll Page
// ══════════════════════════════════════════

async function cmdScrollPage(params) {
  const tabId = params.tabId;
  if (tabId == null) throw new Error('No tabId specified');

  let tab;
  try { tab = await chrome.tabs.get(tabId); } catch (e) { throw new Error(`Tab ${tabId} not found: ${e.message}`); }
  if (tab.url && isProtectedUrl(tab.url)) throw new Error(`Cannot interact with protected page: ${tab.url}`);
  await _assertExpectedDomain(params, tab);

  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    world: 'MAIN',
    func: _scrollPage,
    args: [params.direction || 'down', params.amount || null, params.selector || null],
  });

  if (results && results[0] && results[0].result) return results[0].result;
  return { scrolled: false, error: 'No result from script' };
}

function _scrollPage(direction, amount, selector) {
  const deepQuery = (rawSel, root = document) => {
    if (!rawSel) return null;
    const raw = String(rawSel).trim();
    if (!raw) return null;
    if (raw.includes('>>>')) {
      const parts = raw.split('>>>').map(s => s.trim()).filter(Boolean);
      let cur = root;
      for (let i = 0; i < parts.length; i++) {
        if (!cur) return null;
        const hit = deepQuery(parts[i], cur);
        if (!hit) return null;
        cur = (i < parts.length - 1 && hit.shadowRoot) ? hit.shadowRoot : hit;
      }
      return cur;
    }
    try {
      const direct = root.querySelector(raw);
      if (direct) return direct;
    } catch (_) { return null; }
    const q = [root];
    const visited = new Set([root]);
    let shadows = 0;
    while (q.length && shadows < 256) {
      const sc = q.shift();
      for (const n of (sc.querySelectorAll ? sc.querySelectorAll('*') : [])) {
        if (n.shadowRoot && !visited.has(n.shadowRoot)) {
          visited.add(n.shadowRoot);
          shadows += 1;
          try { const hit = n.shadowRoot.querySelector(raw); if (hit) return hit; } catch (_) {}
          q.push(n.shadowRoot);
        }
      }
    }
    return null;
  };
  // If a selector is given, scroll that element into view (piercing Shadow DOM)
  if (selector) {
    const el = deepQuery(selector);
    if (!el) return { scrolled: false, error: `Element not found: ${selector}` };
    el.scrollIntoView({ behavior: 'instant', block: 'center' });
    const rect = el.getBoundingClientRect();
    return {
      scrolled: true, method: 'scrollIntoView', selector,
      elementPosition: { x: Math.round(rect.x), y: Math.round(rect.y) },
      scrollY: Math.round(window.scrollY),
      scrollHeight: document.documentElement.scrollHeight,
      viewportHeight: window.innerHeight,
      scrollPercent: Math.round((window.scrollY / Math.max(1, document.documentElement.scrollHeight - window.innerHeight)) * 100),
    };
  }

  const pixels = amount || Math.round(window.innerHeight * 0.75);  // Default: 75% viewport
  const beforeY = window.scrollY;

  switch (direction) {
    case 'up':     window.scrollBy(0, -pixels); break;
    case 'down':   window.scrollBy(0, pixels); break;
    case 'top':    window.scrollTo(0, 0); break;
    case 'bottom': window.scrollTo(0, document.documentElement.scrollHeight); break;
    case 'left':   window.scrollBy(-pixels, 0); break;
    case 'right':  window.scrollBy(pixels, 0); break;
    default:       window.scrollBy(0, pixels); break;
  }

  const afterY = window.scrollY;
  const maxScroll = document.documentElement.scrollHeight - window.innerHeight;
  return {
    scrolled: true,
    direction,
    pixelsMoved: Math.round(Math.abs(afterY - beforeY)),
    scrollY: Math.round(afterY),
    scrollHeight: document.documentElement.scrollHeight,
    viewportHeight: window.innerHeight,
    scrollPercent: Math.round((afterY / Math.max(1, maxScroll)) * 100),
    atTop: afterY <= 0,
    atBottom: afterY >= maxScroll - 1,
  };
}

// ══════════════════════════════════════════
//  Navigation: go_back / go_forward
// ══════════════════════════════════════════

async function cmdGoBack(params) {
  const tabId = params.tabId;
  if (tabId == null) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  const before = await chrome.tabs.get(tabId);
  if (before.url && isProtectedUrl(before.url)) {
    throw _tofuError(`Cannot navigate protected page: ${before.url}`, 'precheck', { code: 'protected_url' });
  }
  if (_isOwnServerTab(before)) {
    throw _tofuError('Cannot navigate the Tofu client tab back', 'precheck', { code: 'own_server_tab_protected' });
  }
  await _assertExpectedDomain(params, before);

  await chrome.scripting.executeScript({
    target: { tabId },
    func: () => window.history.back(),
  });

  // Wait for navigation
  await new Promise(r => setTimeout(r, 500));
  await waitForTabLoad(tabId, 10000);

  const tab = await chrome.tabs.get(tabId);
  return { id: tab.id, url: tab.url, title: tab.title, status: tab.status, action: 'back' };
}

async function cmdGoForward(params) {
  const tabId = params.tabId;
  if (tabId == null) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  const before = await chrome.tabs.get(tabId);
  if (before.url && isProtectedUrl(before.url)) {
    throw _tofuError(`Cannot navigate protected page: ${before.url}`, 'precheck', { code: 'protected_url' });
  }
  if (_isOwnServerTab(before)) {
    throw _tofuError('Cannot navigate the Tofu client tab forward', 'precheck', { code: 'own_server_tab_protected' });
  }
  await _assertExpectedDomain(params, before);

  await chrome.scripting.executeScript({
    target: { tabId },
    func: () => window.history.forward(),
  });

  await new Promise(r => setTimeout(r, 500));
  await waitForTabLoad(tabId, 10000);

  const tab = await chrome.tabs.get(tabId);
  return { id: tab.id, url: tab.url, title: tab.title, status: tab.status, action: 'forward' };
}

// ══════════════════════════════════════════
//  Cookies
// ══════════════════════════════════════════

async function cmdGetCookies(params) {
  const rawUrl = typeof params.url === 'string' ? params.url.trim() : '';
  const rawDomain = typeof params.domain === 'string' ? params.domain.trim() : '';
  const expectedDomain = typeof params.expectedDomain === 'string' ? params.expectedDomain.trim() : '';
  if (!rawUrl && !rawDomain && !expectedDomain) {
    throw _tofuError(
      'get_cookies requires an explicit domain, url, or expectedDomain scope',
      'precheck',
      { code: 'missing_cookie_scope' },
    );
  }
  if (rawUrl) {
    if (!/^https?:\/\//i.test(rawUrl) || isProtectedUrl(rawUrl)) {
      throw _tofuError(`Cannot read cookies for protected or non-HTTP(S) URL: ${_urlForDiagnostic(rawUrl)}`, 'precheck', { code: 'protected_url' });
    }
    if (_isOwnServerTab({ url: rawUrl })) {
      throw _tofuError('Cannot read cookies for the Tofu server origin', 'precheck', { code: 'own_server_tab_protected' });
    }
    if (expectedDomain && !hostnameMatchesExpectedDomain(rawUrl, expectedDomain)) {
      throw _tofuError('Cookie URL does not match expectedDomain', 'precheck', { code: 'domain_mismatch' });
    }
  }
  const effectiveDomain = normalizeDomainHost(rawDomain || rawUrl || expectedDomain);
  if (!effectiveDomain) {
    throw _tofuError('Invalid cookie domain scope', 'precheck', { code: 'invalid_cookie_scope' });
  }
  if (expectedDomain && !hostnameMatchesExpectedDomain(effectiveDomain, expectedDomain)) {
    throw _tofuError('Cookie domain does not match expectedDomain', 'precheck', { code: 'domain_mismatch' });
  }
  if (SERVER_URL && hostnameMatchesExpectedDomain(effectiveDomain, SERVER_URL)) {
    throw _tofuError('Cannot read cookies for the Tofu server origin', 'precheck', { code: 'own_server_tab_protected' });
  }

  const details = {};
  if (rawUrl) details.url = rawUrl;
  else details.domain = effectiveDomain;
  if (params.name) details.name = params.name;

  const cookies = await chrome.cookies.getAll(details);
  const authorizedDomain = expectedDomain ? normalizeDomainHost(expectedDomain) : effectiveDomain;
  return cookies
    .filter((c) => hostnameMatchesExpectedDomain(c.domain, authorizedDomain))
    .map(redactCookieRecord);
}

async function cmdCookiePresence(params) {
  const domain = String(params.domain || '');
  if (!domain) return [];
  const wanted = new Set(Array.isArray(params.names) ? params.names : []);
  const matched = new Map();
  for (const cookie of await chrome.cookies.getAll({domain})) {
    const host = cookie.domain.replace(/^\./, '').toLowerCase();
    if (host !== domain && !host.endsWith('.' + domain)) continue;
    if (wanted.size && !wanted.has(cookie.name)) continue;
    const name = wanted.size ? cookie.name : null;
    matched.set(JSON.stringify([host, name]), {domain: host, name});
  }
  return [...matched.values()];
}

async function cmdSetCookie(params) {
  const rawUrl = typeof params.url === 'string' ? params.url.trim() : '';
  if (!/^https?:\/\//i.test(rawUrl) || isProtectedUrl(rawUrl)) {
    throw _tofuError('set_cookie requires an http:// or https:// URL', 'precheck', { code: 'invalid_url' });
  }
  if (_isOwnServerTab({ url: rawUrl })) {
    throw _tofuError('Cannot modify cookies for the Tofu server origin', 'precheck', { code: 'own_server_tab_protected' });
  }
  if (params.expectedDomain && !hostnameMatchesExpectedDomain(rawUrl, params.expectedDomain)) {
    throw _tofuError('Cookie URL does not match expectedDomain', 'precheck', { code: 'domain_mismatch' });
  }
  if (params.domain && params.expectedDomain && !hostnameMatchesExpectedDomain(params.domain, params.expectedDomain)) {
    throw _tofuError('Cookie domain does not match expectedDomain', 'precheck', { code: 'domain_mismatch' });
  }
  const details = { url: rawUrl };
  if (params.name) details.name = params.name;
  if (params.value !== undefined) details.value = params.value;
  if (params.domain) details.domain = params.domain;
  if (params.path) details.path = params.path;
  if (params.secure !== undefined) details.secure = params.secure;
  if (params.expirationDate) details.expirationDate = params.expirationDate;

  const cookie = await chrome.cookies.set(details);
  return cookie ? redactCookieRecord(cookie) : null;
}

async function cmdRemoveCookie(params) {
  const rawUrl = typeof params.url === 'string' ? params.url.trim() : '';
  if (!/^https?:\/\//i.test(rawUrl) || isProtectedUrl(rawUrl)) {
    throw _tofuError('remove_cookie requires an http:// or https:// URL', 'precheck', { code: 'invalid_url' });
  }
  if (_isOwnServerTab({ url: rawUrl })) {
    throw _tofuError('Cannot remove cookies for the Tofu server origin', 'precheck', { code: 'own_server_tab_protected' });
  }
  if (params.expectedDomain && !hostnameMatchesExpectedDomain(rawUrl, params.expectedDomain)) {
    throw _tofuError('Cookie URL does not match expectedDomain', 'precheck', { code: 'domain_mismatch' });
  }
  await chrome.cookies.remove({ url: rawUrl, name: params.name });
  return { removed: true };
}

// Which cookies equal credentials the user's own Tofu server already stores
// (packages/tofu-mcp/src/browser_credentials.rs)? The server sends a one-time HMAC key and
// keyed digests; the comparison runs here, so neither cookie values nor the
// stored credentials cross the bridge. Only matching cookies' identity
// returns. Candidates name a cookie when they come from a Cookie header.
async function cmdMatchCookies(params) {
  const byLength = new Map();
  for (const candidate of Array.isArray(params.candidates) ? params.candidates : []) {
    if (!candidate || typeof candidate.id !== 'string' || typeof candidate.mac !== 'string'
        || !Number.isInteger(candidate.length) || candidate.length <= 0) continue;
    if (!byLength.has(candidate.length)) byLength.set(candidate.length, []);
    byLength.get(candidate.length).push(candidate);
  }
  const rawKey = atob(String(params.key || ''));
  if (!byLength.size || !rawKey) return { matches: [] };
  const keyBytes = Uint8Array.from(rawKey, (ch) => ch.charCodeAt(0));
  const key = await crypto.subtle.importKey(
    'raw', keyBytes, { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);
  const encoder = new TextEncoder();
  const matches = [];
  for (const cookie of await chrome.cookies.getAll({})) {
    const bucket = byLength.get(cookie.value.length);
    if (!bucket) continue;
    const digest = new Uint8Array(
      await crypto.subtle.sign('HMAC', key, encoder.encode(cookie.value)));
    const mac = Array.from(digest, (value) => value.toString(16).padStart(2, '0')).join('');
    for (const candidate of bucket) {
      if (candidate.mac !== mac || (candidate.name && candidate.name !== cookie.name)) continue;
      matches.push({
        id: candidate.id, name: cookie.name, domain: cookie.domain, path: cookie.path,
        hostOnly: cookie.hostOnly, secure: cookie.secure, httpOnly: cookie.httpOnly,
      });
    }
  }
  return { matches };
}

// ══════════════════════════════════════════
//  History & Bookmarks
// ══════════════════════════════════════════

async function cmdGetHistory(params) {
  const results = await chrome.history.search({
    text: params.query || '',
    maxResults: params.maxResults || 100,
    startTime: params.startTime || 0,
  });
  return results.map(h => ({
    id: h.id,
    url: h.url,
    title: h.title,
    lastVisitTime: h.lastVisitTime,
    visitCount: h.visitCount,
  }));
}

async function cmdGetBookmarks(params) {
  const tree = await chrome.bookmarks.getTree();
  function flatten(nodes) {
    const result = [];
    for (const node of (nodes || [])) {
      if (node.url) {
        result.push({ id: node.id, title: node.title, url: node.url });
      }
      if (node.children) result.push(...flatten(node.children));
    }
    return result;
  }
  return flatten(tree);
}

// ══════════════════════════════════════════
//  Tab Management
// ══════════════════════════════════════════

async function cmdCreateTab(params) {
  const requestedUrl = params.url || 'about:blank';
  const captureNavigation = params.waitForLoad === true && requestedUrl !== 'about:blank';
  // A response capture must exist BEFORE the first application request.  When
  // load waiting was requested, create an inert tab first and navigate only
  // after CDP Network is enabled.  The non-waiting path preserves the cheap
  // historical tab-create behavior.
  const opts = { url: captureNavigation ? 'about:blank' : requestedUrl };
  // Default to background (active: false) unless explicitly requested
  opts.active = params.active === true ? true : false;
  if (params.pinned !== undefined) opts.pinned = params.pinned;
  if (params.windowId) opts.windowId = params.windowId;

  const tab = await chrome.tabs.create(opts);
  _rememberAutomationTab(tab.id);
  let captureId = null;
  if (captureNavigation) {
    const timeoutMs = Math.max(1000, Math.min(30000, Number(params.timeoutMs) || 15000));
    try {
      try {
        captureId = (await _startNetworkCapture({
          tabId: tab.id, captureBodies: true,
        }, { allowInertBlank: true })).captureId;
      } catch (captureError) {
        // Capture is best-effort evidence; navigation is the point. Degrade
        // to a plain load wait instead of failing the whole command.
        console.warn('[CreateTab] capture unavailable; plain navigation:',
                     _textForDiagnostic(captureError));
      }
      await chrome.tabs.update(tab.id, { url: requestedUrl });
      await waitForTabLoad(tab.id, timeoutMs);
      if (captureId) {
        await _waitForCapturedPageSettle(tab.id, captureId, timeoutMs);
        await _stopNetworkCaptureInternal(captureId, { remember: true });
        captureId = null;
      }
    } catch (error) {
      // Never strand the inert about:blank tab when the navigation itself
      // could not be carried out.
      try { await chrome.tabs.remove(tab.id); } catch (_) {}
      throw error;
    } finally {
      if (captureId) {
        await _stopNetworkCaptureInternal(captureId, { remember: true }).catch(() => {});
      }
    }
  }
  const current = await chrome.tabs.get(tab.id);
  return { id: current.id, url: current.url, title: current.title,
           windowId: current.windowId, status: current.status };
}

async function cmdCloseTab(params) {
  const tabIds = Array.isArray(params.tabIds) ? params.tabIds : [params.tabId];
  await chrome.tabs.remove(tabIds);
  for (const tabId of tabIds) _recentNetworkByTab.delete(Number(tabId));
  return { closed: tabIds };
}

async function cmdUpdateTab(params) {
  if (params.tabId == null) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  const existing = await chrome.tabs.get(params.tabId);
  if (params.url != null) {
    const targetUrl = String(params.url).trim();
    if (!/^https?:\/\//i.test(targetUrl) || isProtectedUrl(targetUrl)) {
      throw _tofuError(`Cannot navigate tab to protected or non-HTTP(S) URL: ${_urlForDiagnostic(targetUrl)}`, 'precheck', { code: 'protected_url' });
    }
    if (isBinaryAssetUrl(targetUrl)) {
      throw _tofuError(`Refusing to navigate tab to binary asset URL: ${_urlForDiagnostic(targetUrl)}`, 'precheck', { code: 'binary_asset_url' });
    }
    if (_isOwnServerTab(existing)) {
      throw _tofuError('Cannot navigate the Tofu client tab via update_tab', 'precheck', { code: 'own_server_tab_protected' });
    }
  }
  await _assertExpectedDomain(params, existing);

  const updateProps = {};
  if (params.url) updateProps.url = params.url;
  if (params.active !== undefined) updateProps.active = params.active;
  if (params.pinned !== undefined) updateProps.pinned = params.pinned;
  if (params.muted !== undefined) updateProps.muted = params.muted;

  const tab = await chrome.tabs.update(params.tabId, updateProps);
  return { id: tab.id, url: tab.url, title: tab.title };
}

// ══════════════════════════════════════════
//  Fetch URL — background tab with user cookies
// ══════════════════════════════════════════

function _persistTemporaryTabs() {
  const write = _temporaryTabLedgerTail.catch(() => {}).then(() =>
    chrome.storage.session.set({[TEMPORARY_TAB_SESSION_KEY]: [..._temporaryTabIds]}));
  _temporaryTabLedgerTail = write;
  return withTimeout(write, TEMPORARY_TAB_CLEANUP_TIMEOUT_MS,
                     'Temporary tab ownership storage timed out');
}

async function _removeTemporaryTab(tabId) {
  await withTimeout(chrome.tabs.remove(tabId), TEMPORARY_TAB_CLEANUP_TIMEOUT_MS,
                    'Temporary tab cleanup timed out').catch(async (error) => {
    // A user may already have closed this exact tab. Keep the ledger if it
    // still exists so another worker can retry cleanup after a Chrome error.
    const tab = await withTimeout(chrome.tabs.get(tabId),
      TEMPORARY_TAB_CLEANUP_TIMEOUT_MS, 'Temporary tab lookup timed out')
      .catch((lookupError) => {
        if (/No tab with id|Invalid tab ID/i.test(String(lookupError.message))) return null;
        throw lookupError;
      });
    if (tab) throw error;
  });
  _temporaryTabIds.delete(tabId);
  _recentNetworkByTab.delete(tabId);
  await _persistTemporaryTabs();
}

function _recoverTemporaryTabs() {
  if (!_temporaryTabRecovery) {
    _temporaryTabRecovery = (async () => {
      const data = await withTimeout(
        chrome.storage.session.get(TEMPORARY_TAB_SESSION_KEY),
        TEMPORARY_TAB_CLEANUP_TIMEOUT_MS, 'Temporary tab recovery timed out');
      const ids = data && data[TEMPORARY_TAB_SESSION_KEY];
      for (const id of (Array.isArray(ids) ? ids : [])) {
        if (Number.isInteger(id) && id > 0) _temporaryTabIds.add(id);
      }
      await Promise.all([..._temporaryTabIds].map(_removeTemporaryTab));
    })();
  }
  return _temporaryTabRecovery;
}

/* Automation-tab ownership. Chrome cannot tell "a tab the agent opened" from
 * "a tab the human opened"; the extension records that fact at the only
 * moment it is known (the create, or onCreated inheriting openerTabId) and
 * replays it to the server in list_tabs. Persists after session restore so an
 * MV3 wake never clobbers previously recorded automation tabs. */
function _persistAutomationTabs() {
  const write = _automationTabLedgerTail
    .catch(() => false)
    .then(() => _restoreAutomationTabs())
    .then(() => {
      const ids = [..._automationTabIds].slice(-AUTOMATION_TAB_LEDGER_MAX);
      return chrome.storage.session.set({[AUTOMATION_TAB_SESSION_KEY]: ids});
    });
  _automationTabLedgerTail = write.catch(() => {});
  return _automationTabLedgerTail;
}

function _rememberAutomationTab(tabId) {
  const id = Number(tabId);
  if (!Number.isInteger(id) || id <= 0) return;
  _forgottenAutomationTabIds.delete(id);
  _automationTabIds.add(id);
  _persistAutomationTabs();
}

function _forgetAutomationTab(tabId) {
  const id = Number(tabId);
  if (!Number.isInteger(id) || id <= 0) return;
  _forgottenAutomationTabIds.add(id);
  const had = _automationTabIds.delete(id);
  if (had || !_automationTabRestore) {
    _persistAutomationTabs();
  } else {
    _restoreAutomationTabs().then(() => {
      if (_automationTabIds.delete(id)) _persistAutomationTabs();
    }).catch(() => {});
  }
}

function _restoreAutomationTabs() {
  if (!_automationTabRestore) {
    _automationTabRestore = (async () => {
      try {
        const data = await chrome.storage.session.get(AUTOMATION_TAB_SESSION_KEY);
        const ids = data && data[AUTOMATION_TAB_SESSION_KEY];
        for (const id of (Array.isArray(ids) ? ids : [])) {
          if (Number.isInteger(id) && id > 0 && !_forgottenAutomationTabIds.has(id)) {
            _automationTabIds.add(id);
          }
        }
      } catch (_) {
        // A missing ledger only means the server opens its own tab again.
      }
    })();
  }
  return _automationTabRestore;
}

function _createTemporaryTabScope() {
  let tab = null;
  let closed = false;
  let closing = null;
  function assertActive() {
    if (closed) throw new Error('Temporary browser command already settled');
  }
  function close() {
    closed = true;
    if (!tab) return Promise.resolve();
    if (!closing) closing = _removeTemporaryTab(tab.id);
    return closing;
  }
  return {
    assertActive, close,
    async create() {
      await _recoverTemporaryTabs();
      assertActive();
      tab = await chrome.tabs.create({url: 'about:blank', active: false});
      _temporaryTabIds.add(tab.id);
      try {
        // A timed-out create may resolve much later. Close that late tab
        // immediately; never resume capture or navigation for the old command.
        assertActive();
        await _persistTemporaryTabs();
        assertActive();
        return tab;
      } catch (error) {
        await close().catch(() => {});
        throw error;
      }
    },
  };
}

/**
 * Opens a URL in a hidden background tab (inheriting the user's session/cookies),
 * extracts the text content, and closes the tab. This allows fetching pages that
 * require authentication (e.g. HuggingFace private datasets, Medium articles).
 *
 * params: { url, maxChars?, timeoutMs? }
 * returns: { text, title, url, textLength, truncated, meta }
 */
async function cmdFetchUrl(params, temporaryTabs = _createTemporaryTabScope(),
  connection = bridgeConnection()) {
  const url = params.url;
  if (!url) throw new Error('No url specified');
  const maxChars = params.maxChars || 50000;
  const timeoutMs = Math.max(
    1000, Math.min(20000, Number(params.timeoutMs) || 20000));

  if (isProtectedUrl(url)) {
    throw new Error(`Cannot fetch protected URL: ${_urlForDiagnostic(url)}`);
  }

  // Refuse binary assets by extension. Navigating a tab to a PDF/zip/media URL
  // makes Chrome's download manager save it to the user's machine (and yields
  // no scrapable text) — these are fetched/parsed server-side, never here.
  // (The server-side bridge already filters these, but a redirect could still
  // land us on one, so guard defensively.)
  if (isBinaryAssetUrl(url)) {
    throw new Error(
      `Refusing to open binary asset in a tab (would download): ${_urlForDiagnostic(url)}`);
  }

  // Extensionless download endpoints (for example `/download?version=latest`)
  // cannot be recognized from the URL. Inspect authenticated response
  // headers with fetch and cancel its body before opening a tab. `fetch()`
  // never invokes Chrome's download manager, so an attachment cannot leak to
  // the client device. A blocked/unclassifiable probe fails closed; a known
  // file response reuses that exact Response for server transfer.
  const fileReceipt = await _refuseFileResponseBeforeNavigation(
    url, timeoutMs, params.fileTransfer || null, connection);
  if (fileReceipt) return fileReceipt;

  // Create an inert background tab first.  Navigating directly in
  // chrome.tabs.create loses the initial XHR/fetch responses before Network
  // capture can attach — exactly the SPA failure this command must solve.
  let tab;
  try {
    tab = await temporaryTabs.create();
  } catch (e) {
    throw new Error(
      `Failed to create tab for ${_urlForDiagnostic(url)}: ${_textForDiagnostic(e)}`);
  }

  let captureId = null;
  try {
    captureId = (await _startNetworkCapture({
      tabId: tab.id, captureBodies: true,
    }, { allowInertBlank: true })).captureId;
    temporaryTabs.assertActive();
    await chrome.tabs.update(tab.id, { url });
    // Wait for the tab to fully load
    await waitForTabLoad(tab.id, timeoutMs);
    await _waitForCapturedPageSettle(tab.id, captureId, timeoutMs);
    // Keep CDP alive through extraction: its frame/loader and Chrome's document
    // identity must bracket the DOM read, or the HTTP status is unknown.
    const beforeDocument = await _fetchDocumentIdentity(captureId, tab.id);

    // Re-fetch tab info for final URL (after redirects)
    tab = await chrome.tabs.get(tab.id);

    // If it ended up on a protected page (e.g. login redirect), bail
    if (tab.url && isProtectedUrl(tab.url)) {
      throw new Error(
        `Redirected to protected page: ${_urlForDiagnostic(tab.url)}`);
    }
    if (tab.url && isBinaryAssetUrl(tab.url)) {
      throw new Error(
        `Redirected to binary asset (refusing download): ${_urlForDiagnostic(tab.url)}`);
    }

    // Extract text content
    const results = await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      func: _extractContent,
      args: [null, maxChars],
    });

    const afterDocument = await _fetchDocumentIdentity(captureId, tab.id);
    const observedUrl = _documentUrlKey(tab.url);
    tab = await chrome.tabs.get(tab.id);
    if (!observedUrl || observedUrl !== _documentUrlKey(tab.url)) {
      throw new Error('Page changed during content extraction');
    }
    const mainDocument = _fetchMainDocumentReceipt(
      captureId, beforeDocument, afterDocument, results && results[0], tab);
    const network = await _stopNetworkCaptureInternal(
      captureId, { remember: false });
    captureId = null;

    if (results && results[0] && results[0].result) {
      const r = results[0].result;
      r.title = tab.title || '';
      r.url = tab.url || '';
      r.mainDocument = mainDocument;
      if (network) r.network = network;
      return r;
    }

    return { text: '', title: tab.title || '', url: tab.url || '', mainDocument,
      error: 'No content extracted' };
  } finally {
    // Close first: a wedged CDP stop must never hold a search tab open.
    await temporaryTabs.close().catch(() => {});
    if (captureId) {
      await _stopNetworkCaptureInternal(
        captureId, { remember: false }).catch(() => {});
    }
    _recentNetworkByTab.delete(Number(tab.id));
  }
}

function _isTextualResponseType(contentType) {
  const value = String(contentType || '').split(';', 1)[0].trim().toLowerCase();
  if (!value) return false;
  return value.startsWith('text/') ||
    value === 'application/json' || value.endsWith('+json') ||
    value === 'application/xml' || value.endsWith('+xml') ||
    value === 'application/xhtml+xml' ||
    value === 'application/javascript' ||
    value === 'application/x-javascript' ||
    value === 'image/svg+xml';
}

function _responseLooksLikeFile(response) {
  const disposition = response.headers.get('Content-Disposition') || '';
  if (/(?:^|;)\s*(?:attachment\b|filename\*?\s*=)/i.test(disposition)) {
    return true;
  }
  const contentType = response.headers.get('Content-Type') || '';
  // Only a positively textual response is safe to open in a hidden tab.
  // Missing/unknown metadata stays on the byte-transfer path: guessing
  // "page" here can make Chrome's download manager write to the client.
  return !_isTextualResponseType(contentType);
}

async function _refuseFileResponseBeforeNavigation(
  url, timeoutMs, fileTransfer, connection = bridgeConnection(),
) {
  const controller = new AbortController();
  const probeStartedAt = _monotonicNowMs();
  const fileOperationBudgetMs = fileTransfer
    ? Math.max(1000, Math.min(
      30000, Number(fileTransfer.timeoutMs) || Number(timeoutMs) || 20000))
    : null;
  let timer = setTimeout(
    () => controller.abort(), Math.max(1000, Math.min(
      8000, Number(timeoutMs) || 20000,
      fileOperationBudgetMs || 8000)));
  let response = null;
  try {
    response = await fetch(url, {
      method: 'GET', credentials: 'include', redirect: 'follow',
      cache: 'no-store', signal: controller.signal,
    });
    if (response.url && isProtectedUrl(response.url)) {
      const error = new Error(
        `Redirected to protected page: ${_urlForDiagnostic(response.url)}`);
      error.tofuFileProbeDecision = true;
      throw error;
    }
    if (_responseLooksLikeFile(response)) {
      if (fileTransfer && fileTransfer.transferId && fileTransfer.transferToken) {
        clearTimeout(timer);
        timer = null;
        // Reuse this exact authenticated response. Download URLs can be
        // single-use or signed, so probing once and fetching again is not an
        // acceptable transport contract.
        try {
          const remainingTransferMs = Math.floor(
            fileOperationBudgetMs - (_monotonicNowMs() - probeStartedAt));
          if (remainingTransferMs < 1000) {
            throw new Error(
              'Browser file-transfer deadline elapsed during response classification');
          }
          return await cmdFetchFileToServer({
            ...fileTransfer, url,
            timeoutMs: remainingTransferMs,
            _response: response, _controller: controller,
          }, connection);
        } catch (error) {
          // A classified file must fail closed. Falling through to tab
          // navigation here would resurrect the client-download bug.
          error.tofuFileProbeDecision = true;
          throw error;
        }
      }
      const contentType = response.headers.get('Content-Type') || 'unknown type';
      const error = new Error(
        `Resource is a file (${contentType}); use browser-to-server file transfer`);
      error.tofuFileProbeDecision = true;
      throw error;
    }
  } catch (error) {
    if (error && error.tofuFileProbeDecision) throw error;
    // A failed/blocked probe says nothing about the response type. Navigating
    // anyway would turn an unclassified attachment into a client download, so
    // this read path must fail closed.
    const guarded = new Error(
      `Could not safely classify response before navigation: ${_textForDiagnostic(error)}`);
    guarded.tofuFileProbeDecision = true;
    throw guarded;
  } finally {
    if (timer) clearTimeout(timer);
    if (response && response.body) {
      try { await response.body.cancel(); } catch (_) {}
    }
  }
}

function _transferHeaders(token, contentType, chunkSha256, connection) {
  const headers = {...connection.headers};
  headers['X-Browser-Client-Id'] = connection.clientId;
  headers['X-Transfer-Token'] = String(token || '');
  headers['Content-Type'] = contentType || 'application/json';
  if (chunkSha256) headers['X-Chunk-SHA256'] = chunkSha256;
  return headers;
}

function _transferErrorMessage(data, status) {
  const raw = data && data.error;
  const message = typeof raw === 'string'
    ? raw
    : (raw && (raw.message || raw.detail)) || `HTTP ${status}`;
  const code = data && data.code;
  return code ? `${code}: ${message}` : message;
}

async function _transferRequest(path, options, connection = bridgeConnection()) {
  const opts = options || {};
  let lastError = null;
  const attempts = opts.retry ? 2 : 1;
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    try {
      const response = await fetch(`${connection.serverUrl}${path}`, {
        method: opts.method || 'POST',
        headers: _transferHeaders(
          opts.token, opts.contentType, opts.chunkSha256, connection),
        credentials: 'include',
        body: opts.body,
        signal: opts.signal,
      });
      const data = await response.json().catch((error) => {
        if (opts.signal && opts.signal.aborted) throw error;
        return null;
      });
      if (!response.ok) {
        const error = new Error(_transferErrorMessage(data, response.status));
        error.status = response.status;
        if (response.status < 500 || attempt + 1 >= attempts) throw error;
        lastError = error;
        continue;
      }
      return data || {};
    } catch (error) {
      lastError = error;
      // An expired operation cannot recover by reusing its aborted signal.
      if (opts.signal && opts.signal.aborted) throw error;
      if (error && error.status && error.status < 500) throw error;
      if (attempt + 1 >= attempts) throw error;
    }
  }
  throw lastError || new Error('Browser file-transfer request failed');
}

function _suggestedResponseFilename(response, fallbackUrl) {
  // Content-Disposition parsing is server-authoritative. This hint is only
  // the final response URL basename when the header has no usable filename.
  try {
    return decodeURIComponent(new URL(response.url || fallbackUrl).pathname
      .split('/').filter(Boolean).pop() || '');
  } catch (_) { return ''; }
}

async function _sha256Hex(bytes) {
  const view = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  const exact = view.byteOffset === 0 && view.byteLength === view.buffer.byteLength
    ? view.buffer
    : view.buffer.slice(view.byteOffset, view.byteOffset + view.byteLength);
  const digest = new Uint8Array(await crypto.subtle.digest('SHA-256', exact));
  return Array.from(digest, (value) => value.toString(16).padStart(2, '0')).join('');
}

/**
 * Read a response with credentials allowed by Chrome's cookie policy and
 * stream it into the issuing Tofu server's bounded staging store. This
 * function never extracts/replays cookies and never calls chrome.downloads,
 * so it never writes to the client Downloads folder.
 */
async function cmdFetchFileToServer(params, connection = bridgeConnection()) {
  const transferRequest = (path, options) => _transferRequest(path, options, connection);
  const url = String(params.url || '').trim();
  const transferId = String(params.transferId || '').trim();
  const transferToken = String(params.transferToken || '').trim();
  const maxBytes = Math.max(1, Number(params.maxBytes) || 0);
  const chunkBytes = Math.max(
    16 * 1024, Math.min(256 * 1024, Number(params.chunkBytes) || 256 * 1024));
  const timeoutMs = Math.max(
    1000, Math.min(115000, Number(params.timeoutMs) || 110000));
  if (!url || !transferId || !transferToken || !maxBytes) {
    throw new Error('Incomplete browser-to-server file-transfer command');
  }
  if (isProtectedUrl(url)) {
    throw new Error(`Cannot fetch protected URL: ${_urlForDiagnostic(url)}`);
  }

  const controller = params._controller || new AbortController();
  let phase = 'requesting upstream response';
  let readBytes = 0;
  let totalBytes = 0;
  let timeoutError = null;
  const timer = setTimeout(() => {
    timeoutError = new Error(
      `browser_file_transfer_timeout: Timed out after ${timeoutMs / 1000}s ` +
      `while ${phase} (${readBytes} bytes read, ${totalBytes} bytes staged)`);
    controller.abort(timeoutError);
  }, timeoutMs);
  const basePath = `/api/browser/file-transfers/${encodeURIComponent(transferId)}`;
  let completed = false;
  let reader = null;
  let response = null;
  try {
    response = params._response || await fetch(url, {
        method: 'GET', credentials: 'include', redirect: 'follow',
        cache: 'no-store', signal: controller.signal,
      });
    if (!response.ok) {
      throw new Error(`Upstream file request returned HTTP ${response.status}`);
    }
    if (!response.url || isProtectedUrl(response.url)) {
      throw new Error(
        `File request redirected to a protected URL: ${_urlForDiagnostic(response.url)}`);
    }
    const rawLength = response.headers.get('Content-Length');
    const contentEncoding = (
      response.headers.get('Content-Encoding') || '').trim().toLowerCase();
    // Fetch exposes decoded body bytes, while Content-Length can describe the
    // compressed wire body. Only compare lengths when those units match.
    const contentLength = (!contentEncoding || contentEncoding === 'identity')
      && rawLength && /^\d+$/.test(rawLength.trim())
      ? Number(rawLength) : null;
    if (contentLength != null && contentLength > maxBytes) {
      throw new Error(`Browser response exceeds the ${maxBytes}-byte limit`);
    }
    phase = 'starting server transfer';
    await transferRequest(`${basePath}/start`, {
      token: transferToken,
      signal: controller.signal,
      body: JSON.stringify({
        finalUrl: response.url,
        responseStatus: response.status,
        contentType: (response.headers.get('Content-Type') || '').slice(0, 200),
        contentDisposition: (
          response.headers.get('Content-Disposition') || '').slice(0, 1024),
        contentLength,
        suggestedFilename: _suggestedResponseFilename(response, url).slice(0, 240),
      }),
      retry: true,
    });
    if (!response.body) throw new Error('Browser response body is not streamable');

    reader = response.body.getReader();
    let sequence = 0;
    let pendingBytes = 0;
    const pending = new Uint8Array(chunkBytes);
    const maxChunks = Math.max(1, Math.ceil(maxBytes / (16 * 1024)));

    const sendPendingChunk = async () => {
      if (!pendingBytes) return;
      if (sequence >= maxChunks) {
        throw new Error('Browser response exceeded the bounded chunk count');
      }
      const chunk = pending.subarray(0, pendingBytes);
      const chunkSha256 = await _sha256Hex(chunk);
      phase = 'uploading server chunk';
      await transferRequest(`${basePath}/chunks/${sequence}`, {
        method: 'PUT', token: transferToken,
        contentType: 'application/octet-stream', chunkSha256,
        body: chunk, signal: controller.signal, retry: true,
      });
      totalBytes += pendingBytes;
      pendingBytes = 0;
      sequence += 1;
    };

    while (true) {
      phase = 'reading upstream body';
      const {done, value} = await reader.read();
      if (done) break;
      const incoming = value instanceof Uint8Array ? value : new Uint8Array(value || []);
      readBytes += incoming.byteLength;
      if (totalBytes + pendingBytes + incoming.byteLength > maxBytes) {
        controller.abort();
        throw new Error(`Browser response exceeds the ${maxBytes}-byte limit`);
      }
      let offset = 0;
      while (offset < incoming.byteLength) {
        const copied = Math.min(
          chunkBytes - pendingBytes, incoming.byteLength - offset);
        pending.set(incoming.subarray(offset, offset + copied), pendingBytes);
        pendingBytes += copied;
        offset += copied;
        if (pendingBytes === chunkBytes) await sendPendingChunk();
      }
    }
    await sendPendingChunk();
    phase = 'committing server file';
    const receipt = await transferRequest(`${basePath}/complete`, {
      token: transferToken,
      signal: controller.signal,
      body: JSON.stringify({totalBytes, chunkCount: sequence}),
      retry: true,
    });
    if (receipt.transferId !== transferId || receipt.location !== 'server_staging') {
      throw new Error('Server returned a mismatched file-transfer receipt');
    }
    completed = true;
    return receipt;
  } catch (error) {
    // Fetch/read errors may omit signal.reason. The owned timer is the
    // authority for a deadline; unrelated aborts retain their original cause.
    throw timeoutError || error;
  } finally {
    clearTimeout(timer);
    if (!completed) {
      controller.abort();
      if (reader) {
        try { await reader.cancel(); } catch (_) {
          // Abort can already have errored/closed this reader.
        }
      } else if (response && response.body) {
        try { await response.body.cancel(); } catch (_) {
          // A header/start refusal still owns the unlocked upstream body.
        }
      }
    }
    if (!completed) {
      // Cleanup uses a fresh request rather than the aborted transfer signal.
      const cleanupController = new AbortController();
      const cleanupTimer = setTimeout(() => cleanupController.abort(), 5000);
      try {
        await transferRequest(basePath, {
          method: 'DELETE', token: transferToken,
          signal: cleanupController.signal, retry: false,
        });
      } catch (_) {
        // The server registry also owns an inactivity TTL; cleanup is bounded
        // best effort and must never hold command settlement open forever.
      } finally {
        clearTimeout(cleanupTimer);
      }
    }
  }
}

function _mergeResearchSnapshot(accumulator, snapshot, maxChars) {
  if (!snapshot) return 0;
  if (!accumulator.snapshot) accumulator.snapshot = {text: '', records: [], media_count: 0, empty: true, blocked: false};
  const out = accumulator.snapshot;
  let added = 0;
  for (const record of snapshot.records) {
    if (out.records.length >= 40) break;
    if (out.records.some(old => old.url === record.url)) continue;
    const size = record.url.length + record.title.length + record.snippet.length;
    if ((accumulator.recordChars || 0) + size > maxChars) break;
    out.records.push(record);
    accumulator.recordChars = (accumulator.recordChars || 0) + size;
    added += size;
  }
  out.media_count = Math.max(out.media_count, snapshot.media_count);
  out.blocked = snapshot.blocked;
  out.empty = out.empty && snapshot.empty;

  out.truncated = !!(out.truncated || snapshot.truncated || out.records.length >= 40);
  out.text = accumulator.lines.join('\n').slice(0, Math.max(0, maxChars - (accumulator.recordChars || 0)));
  return added;
}

function _researchPageSignals(maxChars, expectedOrigin) {
  if (expectedOrigin && location.origin !== expectedOrigin) return {originMismatch: location.href};
  const cap = Math.max(1000, Math.min(30000, Number(maxChars) || 30000));
  // Clean visible text is supplied by the isolated, bounded DOM snapshot.
  const fullText = '';
  const shadowCount = 0;
  const stateNames = [
    '__INITIAL_STATE__', '__PRELOADED_STATE__', '__NEXT_DATA__', '__NUXT__',
    '__APOLLO_STATE__', '__REMIX_CONTEXT__',
  ];
  const initialState = {};
  const initialStatePayloads = {};
  let stateChars = 0;
  const preview = (value) => {
    const seen = new WeakSet();
    let remaining = 60000;
    let nodes = 0;
    const clone = (child, depth) => {
      if (remaining <= 0 || nodes++ >= 1200) return '[truncated]';
      if (child == null || typeof child === 'boolean' || typeof child === 'number') {
        remaining -= 16;
        return child;
      }
      if (typeof child === 'string') {
        const out = child.slice(0, Math.min(2000, Math.max(0, remaining)));
        remaining -= out.length + 2;
        return out;
      }
      if (typeof child === 'bigint') return String(child);
      if (typeof child === 'function') return '[function]';
      if (!child || typeof child !== 'object') return String(child);
      if (seen.has(child)) return '[circular]';
      if (depth >= 8) return '[depth limit]';
      seen.add(child);
      if (Array.isArray(child)) {
        const out = [];
        for (const item of child.slice(0, 50)) {
          if (remaining <= 0) break;
          out.push(clone(item, depth + 1));
        }
        if (child.length > out.length) out.push(`[${child.length - out.length} more items]`);
        return out;
      }
      const out = {};
      for (const key of Object.keys(child).slice(0, 50)) {
        if (remaining <= 0) break;
        remaining -= String(key).length + 4;
        try { out[key] = clone(child[key], depth + 1); }
        catch (_) { out[key] = '[unavailable]'; }
      }
      return out;
    };
    try {
      return JSON.stringify(clone(value, 0));
    } catch (_) {
      return '';
    }
  };
  for (const name of stateNames) {
    let value;
    try { value = window[name]; } catch (_) { value = undefined; }
    if (name === '__NEXT_DATA__' && value == null) {
      try {
        const node = document.querySelector('script#__NEXT_DATA__[type="application/json"]');
        if (node && node.textContent) value = JSON.parse(node.textContent);
      } catch (_) {}
    }
    const present = value != null;
    initialState[name] = present;
    if (!present || stateChars >= 160000) continue;
    const serialized = preview(value);
    if (!serialized) continue;
    const remaining = 160000 - stateChars;
    initialStatePayloads[name] = serialized.slice(0, Math.min(60000, remaining));
    stateChars += initialStatePayloads[name].length;
  }
  if (stateChars < 160000) {
    const jsonLd = [];
    for (const node of document.querySelectorAll('script[type="application/ld+json"]')) {
      if (jsonLd.length >= 8) break;
      const value = String(node.textContent || '').trim();
      if (value) jsonLd.push(value.slice(0, 20000));
    }
    if (jsonLd.length) initialStatePayloads.JSON_LD = `[${jsonLd.join(',')}]`.slice(0, 60000);
  }
  let framework = 'unknown';
  if (window.__NEXT_DATA__) framework = 'Next.js';
  else if (window.__NUXT__) framework = 'Nuxt';
  else if (window.__VUE_DEVTOOLS_GLOBAL_HOOK__ || window.Vue) framework = 'Vue';
  else if (window.__REACT_DEVTOOLS_GLOBAL_HOOK__ || window.React) framework = 'React';
  else if (window.angular) framework = 'Angular';
  const root = document.scrollingElement || document.documentElement;
  const text = fullText.slice(0, cap);
  return {
    url: location.href, title: document.title || '', text,
    textLength: fullText.length,
    initialState, initialStatePayloads, framework, shadowRootCount: shadowCount,
    fingerprint: [location.href, document.title, fullText.length,
      fullText.slice(-400), root ? root.scrollHeight : 0].join('|'),
  };
}

function _researchScrollStep(expectedOrigin) {
  if (expectedOrigin && location.origin !== expectedOrigin) return {originMismatch: location.href};
  const root = document.scrollingElement || document.documentElement;
  let target = root;
  let bestScore = root ? Math.max(0, root.scrollHeight - root.clientHeight) *
    Math.max(1, Math.min(root.clientWidth || window.innerWidth, window.innerWidth)) : 0;
  const candidates = document.querySelectorAll('main,section,article,div,ul,ol,[role="main"],[role="list"]');
  const scanLimit = Math.min(candidates.length, 5000);
  for (let index = 0; index < scanLimit; index++) {
    const el = candidates[index];
    const range = el.scrollHeight - el.clientHeight;
    if (range < 160 || el.clientHeight < 120 || el.clientWidth < 160) continue;
    const style = getComputedStyle(el);
    if (!/(?:auto|scroll)/.test(style.overflowY || '')) continue;
    const score = range * Math.min(el.clientWidth, window.innerWidth || el.clientWidth);
    if (score > bestScore) {
      bestScore = score;
      target = el;
    }
  }
  if (!target) return {scrolled: false, atBottom: true, reason: 'no-scroll-root'};
  const isDocument = target === root;
  const before = isDocument ? window.scrollY : target.scrollTop;
  const viewport = isDocument ? window.innerHeight : target.clientHeight;
  const maximum = Math.max(0, target.scrollHeight - viewport);
  const amount = Math.max(400, Math.round(viewport * 0.88));
  const next = Math.min(maximum, before + amount);
  if (isDocument) window.scrollTo(0, next);
  else target.scrollTop = next;
  const after = isDocument ? window.scrollY : target.scrollTop;
  return {
    scrolled: after !== before, atBottom: after >= maximum - 2,
    before: Math.round(before), after: Math.round(after),
    scrollHeight: target.scrollHeight, viewportHeight: viewport,
    target: isDocument ? 'document' : `${target.tagName.toLowerCase()}${target.id ? '#' + target.id : ''}`,
  };
}

function _researchAdvancePagination(mode, expectedOrigin) {
  if (expectedOrigin && location.origin !== expectedOrigin) return {originMismatch: location.href};
  const normalizedMode = String(mode || 'auto');
  const roots = Array.from(document.querySelectorAll(
    'nav,[role="navigation"],[aria-label*="pagin" i],[class*="pagination" i],[class*="pager" i]'));
  const candidates = [];
  const seen = new Set();
  const addCandidate = (el) => {
    if (!el || seen.has(el)) return;
    seen.add(el);
    candidates.push(el);
  };
  // Outside a semantic pagination container, only an explicit rel=next link
  // is trusted. A generic button named "Next" may submit a wizard or form.
  for (const el of document.querySelectorAll('a[rel~="next"][href],link[rel~="next"][href]')) {
    addCandidate(el);
  }
  for (const root of roots.slice(0, 30)) {
    if (root.matches && root.matches('a[href],button,[role="button"]')) addCandidate(root);
    for (const el of root.querySelectorAll('a[href],button,[role="button"]')) {
      addCandidate(el);
      if (candidates.length >= 300) break;
    }
  }
  const visible = (el) => {
    const rect = el.getBoundingClientRect();
    const style = getComputedStyle(el);
    return rect.width > 0 && rect.height > 0 && style.display !== 'none' &&
      style.visibility !== 'hidden' && !el.disabled &&
      el.getAttribute('aria-disabled') !== 'true' &&
      !/(?:^|\s)(?:disabled|is-disabled)(?:\s|$)/i.test(el.className || '');
  };
  const labelOf = (el) => String(
    (el && el.getAttribute && el.getAttribute('aria-label')) ||
    (el && el.getAttribute && el.getAttribute('title')) ||
    el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim();
  const isNext = (el) => {
    const label = labelOf(el);
    const rel = String(el.getAttribute('rel') || '');
    const classes = `${el.className || ''} ${(el.parentElement && el.parentElement.className) || ''}`;
    if (/\bnext\b/i.test(rel)) return true;
    if (/^(?:next(?: page)?|下一页|下页|后一页|更多|加载更多|load more|show more|›|»|>)$/i.test(label)) return true;
    return /(?:^|[-_\s])next(?:[-_\s]|$)/i.test(classes) &&
      !/(?:^|[-_\s])prev(?:ious)?(?:[-_\s]|$)/i.test(classes);
  };
  let target = candidates.find((el) => visible(el) && isNext(el));
  if (!target) {
    for (const root of roots) {
      const current = root.querySelector('[aria-current="page"],.active,.is-active,.selected');
      const currentNumber = Number(labelOf(current || {}));
      if (!Number.isFinite(currentNumber)) continue;
      target = Array.from(root.querySelectorAll('a[href],button,[role="button"]'))
        .find((el) => visible(el) && Number(labelOf(el)) === currentNumber + 1);
      if (target) break;
    }
  }
  if (!target) return {advanced: false, reason: 'no-safe-next-control'};
  const label = labelOf(target).slice(0, 120);
  const href = /^(?:A|LINK)$/.test(target.tagName || '') ? target.href : '';
  if (href) {
    let next;
    try { next = new URL(href, location.href); } catch (_) {
      return {advanced: false, reason: 'invalid-next-url'};
    }
    if (next.origin !== location.origin) {
      return {advanced: false, reason: 'cross-origin-next-blocked'};
    }
    return {advanced: true, kind: 'link', href: next.href, label};
  }
  if (normalizedMode !== 'auto') {
    return {advanced: false, reason: 'button-pagination-disabled'};
  }
  target.scrollIntoView({block: 'center', behavior: 'instant'});
  target.click();
  return {advanced: true, kind: 'click', label};
}

function _appendResearchText(accumulator, rawText, maxChars) {
  const lines = String(rawText || '').split(/\r?\n/);
  let added = 0;
  for (const raw of lines) {
    if (accumulator.seen.size >= 10000) {
      accumulator.truncated = true;
      break;
    }
    const line = raw.replace(/[\t ]+/g, ' ').trim().slice(0, 2000);
    if (!line || accumulator.seen.has(line)) continue;
    const extra = line.length + (accumulator.lines.length ? 1 : 0);
    if (accumulator.chars + extra > maxChars) {
      accumulator.truncated = true;
      break;
    }
    accumulator.seen.add(line);
    accumulator.lines.push(line);
    accumulator.chars += extra;
    added += extra;
  }
  return added;
}

class ResearchOriginChanged extends Error {
  constructor(url) {
    super('Research stopped after a cross-origin navigation');
    this.url = String(url || '');
  }
}

function _checkResearchOriginResult(result) {
  if (result && result.originMismatch) throw new ResearchOriginChanged(result.originMismatch);
  return result;
}

async function _requireResearchOrigin(tabId, expectedOrigin) {
  const tab = await chrome.tabs.get(tabId);
  let actual = '';
  try { actual = new URL(tab.url || '').origin; } catch (_) {}
  if (actual !== expectedOrigin) throw new ResearchOriginChanged(tab.url);
  return tab;
}

async function _readResearchSignals(tabId, maxChars, expectedOrigin) {
  await _requireResearchOrigin(tabId, expectedOrigin);
  try {
    const results = await chrome.scripting.executeScript({
      target: {tabId: Number(tabId)}, world: 'MAIN',
      func: _researchPageSignals, args: [maxChars, expectedOrigin],
    });
    const signals = results && results[0] && results[0].result || null;
    _checkResearchOriginResult(signals);
    if (!signals) return null;
    const snapshots = await chrome.scripting.executeScript({
      target: {tabId: Number(tabId)}, func: _extractContent,
      args: ['', maxChars, 'rendered', expectedOrigin],
    });
    const snapshot = snapshots && snapshots[0] && snapshots[0].result;
    _checkResearchOriginResult(snapshot);
    if (snapshot) {
      signals.contentSnapshot = snapshot;
      signals.text = [snapshot.text, ...snapshot.records.map(r => r.snippet)].join('\n').slice(0, maxChars);
      signals.textLength = snapshot.text.length;
      signals.fingerprint += '|' + snapshot.text.slice(-400) + '|' + snapshot.records.map(r => r.url).join('|');
    }
    return signals;
  } catch (error) {
    if (error instanceof ResearchOriginChanged) throw error;
    return null;
  }
}

async function cmdResearchUrl(params, temporaryTabs = _createTemporaryTabScope()) {
  const requestedUrl = String(params.url || '');
  if (!requestedUrl) throw new Error('No url specified');
  if (isProtectedUrl(requestedUrl)) {
    throw new Error(
      `Cannot research protected URL: ${_urlForDiagnostic(requestedUrl)}`);
  }
  if (isBinaryAssetUrl(requestedUrl)) {
    throw new Error(
      `Refusing to research binary asset: ${_urlForDiagnostic(requestedUrl)}`);
  }
  const maxChars = Math.max(1000, Math.min(80000, Number(params.maxChars) || 60000));
  const maxScrolls = Math.max(0, Math.min(8, Number(params.maxScrolls) || 0));
  const maxPages = Math.max(1, Math.min(5, Number(params.maxPages) || 1));
  const pagination = ['auto', 'links', 'none'].includes(String(params.pagination))
    ? String(params.pagination) : 'auto';
  const timeoutMs = Math.max(10000, Math.min(65000, Number(params.timeoutMs) || 65000));
  const deadline = Date.now() + timeoutMs;
  let requestedOrigin;
  try { requestedOrigin = new URL(requestedUrl).origin; }
  catch (_) { throw new Error(`Invalid URL: ${requestedUrl}`); }

  let tab = await temporaryTabs.create();
  let captureId = null;
  const accumulator = {lines: [], seen: new Set(), chars: 0, truncated: false};
  let firstSignals = null;
  let lastSignals = null;
  let pagesVisited = 1;
  let scrollsCompleted = 0;
  let stopReason = 'complete';
  const seenFingerprints = new Set();
  try {
    captureId = (await _startNetworkCapture({
      tabId: tab.id, captureBodies: true, captureHints: params.captureHints,
    }, { allowInertBlank: true })).captureId;
    temporaryTabs.assertActive();
    await chrome.tabs.update(tab.id, {url: requestedUrl});
    await waitForTabLoad(tab.id, Math.min(20000, timeoutMs));
    await _waitForCapturedPageSettle(tab.id, captureId, Math.min(15000, timeoutMs));
    tab = await _requireResearchOrigin(tab.id, requestedOrigin);
    lastSignals = await _readResearchSignals(tab.id, maxChars, requestedOrigin);
    firstSignals = lastSignals;
    if (lastSignals) {
      seenFingerprints.add(String(lastSignals.fingerprint || ''));
      _appendResearchText(accumulator, lastSignals.text, maxChars);
      _mergeResearchSnapshot(accumulator, lastSignals.contentSnapshot, maxChars);
    }
    for (let pageIndex = 0; pageIndex < maxPages && Date.now() < deadline; pageIndex++) {
      let stagnantScrolls = 0;
      for (let scrollIndex = 0; scrollIndex < maxScrolls && Date.now() < deadline; scrollIndex++) {
        temporaryTabs.assertActive();
        await _requireResearchOrigin(tab.id, requestedOrigin);
        const scrollResult = await chrome.scripting.executeScript({
          target: {tabId: tab.id}, world: 'MAIN', func: _researchScrollStep,
          args: [requestedOrigin],
        });
        const scroll = scrollResult && scrollResult[0] && scrollResult[0].result || {};
        _checkResearchOriginResult(scroll);
        await _waitForCapturedPageSettle(tab.id, captureId, Math.min(5000, deadline - Date.now()));
        const signals = await _readResearchSignals(tab.id, maxChars, requestedOrigin);
        const added = signals ? _appendResearchText(accumulator, signals.text, maxChars) +
          _mergeResearchSnapshot(accumulator, signals.contentSnapshot, maxChars) : 0;
        lastSignals = signals || lastSignals;
        scrollsCompleted++;
        stagnantScrolls = added > 0 ? 0 : stagnantScrolls + 1;
        if ((!scroll.scrolled && scroll.atBottom) || (scroll.atBottom && stagnantScrolls >= 2)) break;
      }
      if (pageIndex + 1 >= maxPages || pagination === 'none' || Date.now() >= deadline) {
        stopReason = Date.now() >= deadline ? 'time_budget' :
          (pageIndex + 1 >= maxPages ? 'page_limit' : 'scroll_complete');
        break;
      }
      temporaryTabs.assertActive();
      await _requireResearchOrigin(tab.id, requestedOrigin);
      const advanceRows = await chrome.scripting.executeScript({
        target: {tabId: tab.id}, world: 'MAIN', func: _researchAdvancePagination,
        args: [pagination, requestedOrigin],
      });
      const advance = advanceRows && advanceRows[0] && advanceRows[0].result || {};
      _checkResearchOriginResult(advance);
      if (!advance.advanced) {
        stopReason = advance.reason || 'no-next-page';
        break;
      }
      temporaryTabs.assertActive();
      if (advance.kind === 'link') await chrome.tabs.update(tab.id, {url: advance.href});
      await waitForTabLoad(tab.id, Math.min(15000, Math.max(1000, deadline - Date.now())));
      await _waitForCapturedPageSettle(tab.id, captureId, Math.min(5000, deadline - Date.now()));
      tab = await _requireResearchOrigin(tab.id, requestedOrigin);
      const signals = await _readResearchSignals(tab.id, maxChars, requestedOrigin);
      const fingerprint = String(signals && signals.fingerprint || '');
      const added = signals ? _appendResearchText(accumulator, signals.text, maxChars) +
          _mergeResearchSnapshot(accumulator, signals.contentSnapshot, maxChars) : 0;
      if (!signals || (seenFingerprints.has(fingerprint) && added === 0)) {
        stopReason = 'pagination_stalled';
        break;
      }
      seenFingerprints.add(fingerprint);
      lastSignals = signals;
      pagesVisited++;
    }
    const network = await _stopNetworkCaptureInternal(captureId, {remember: false});
    captureId = null;
    tab = await _requireResearchOrigin(tab.id, requestedOrigin);
    let cookieNames = [];
    try {
      const cookies = await chrome.cookies.getAll({url: tab.url || requestedUrl});
      cookieNames = Array.from(new Set(cookies.map((cookie) => cookie.name))).slice(0, 80);
    } catch (_) {}
    return {
      requestedUrl, url: tab.url || '', title: tab.title || '',
      collectedText: accumulator.lines.join('\n'),
      ...(accumulator.snapshot ? {contentSnapshot: accumulator.snapshot} : {}),
      textLength: accumulator.chars, truncated: accumulator.truncated,
      framework: (firstSignals && firstSignals.framework) ||
        (lastSignals && lastSignals.framework) || 'unknown',
      initialState: firstSignals && firstSignals.initialState || {},
      initialStatePayloads: firstSignals && firstSignals.initialStatePayloads || {},
      cookieNames, network,
      research: {pagesVisited, scrollsCompleted, stopReason,
        maxPages, maxScrolls, pagination, elapsedMs: timeoutMs - Math.max(0, deadline - Date.now())},
    };
  } catch (error) {
    if (!(error instanceof ResearchOriginChanged)) throw error;
    return {
      requestedUrl, url: error.url, title: '', collectedText: '', textLength: 0,
      truncated: false, network: {responses: []},
      research: {pagesVisited, scrollsCompleted, stopReason: 'cross_origin_redirect',
        maxPages, maxScrolls, pagination, elapsedMs: timeoutMs - Math.max(0, deadline - Date.now())},
    };
  } finally {
    await temporaryTabs.close().catch(() => {});
    if (captureId) await _stopNetworkCaptureInternal(captureId, {remember: false}).catch(() => {});
    if (tab && tab.id != null) _recentNetworkByTab.delete(Number(tab.id));
  }
}

async function cmdNavigate(params) {
  const tabId = params.tabId;
  const url = String(params.url || '').trim();
  if (!tabId) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  if (!url) throw _tofuError('No url specified', 'precheck', { code: 'missing_url' });
  if (!/^https?:\/\//i.test(url) || isProtectedUrl(url)) {
    throw _tofuError(`Cannot navigate to protected or non-HTTP(S) URL: ${_urlForDiagnostic(url)}`, 'precheck', { code: 'protected_url' });
  }
  if (isBinaryAssetUrl(url)) {
    throw _tofuError(`Refusing to navigate tab to binary asset URL: ${_urlForDiagnostic(url)}`, 'precheck', { code: 'binary_asset_url' });
  }

  const target = await chrome.tabs.get(tabId);
  await _assertExpectedDomain(params, target);
  if (_isOwnServerTab(target)) {
    // The Tofu client tab is never navigated — open the destination in a new
    // tab (same capture-before-navigation flow) and tell the server, which
    // re-binds the working tab to the new id. The new tab stays in the
    // background unless the caller asked for focus: replacing the chat is
    // bad, yanking the window away from the chat is worse.
    const created = await cmdCreateTab({
      url, active: params.active === true,
      waitForLoad: params.waitForLoad,
      timeoutMs: params.timeoutMs,
    });
    created.redirectedToNewTab = true;
    created.protectedTabId = tabId;
    return created;
  }

  let captureId = null;
  try {
    if (params.waitForLoad) {
      try {
        captureId = (await cmdNetworkCaptureStart({
          tabId, captureBodies: true,
        })).captureId;
      } catch (captureError) {
        console.warn('[Navigate] capture unavailable; plain navigation:',
                     _textForDiagnostic(captureError));
      }
    }
    await chrome.tabs.update(tabId, { url });

    if (params.waitForLoad) {
      await waitForTabLoad(tabId, 15000);
      if (captureId) {
        await _waitForCapturedPageSettle(tabId, captureId, 15000);
        await _stopNetworkCaptureInternal(captureId, { remember: true });
        captureId = null;
      }
    }
  } finally {
    if (captureId) {
      await _stopNetworkCaptureInternal(captureId, { remember: true }).catch(() => {});
    }
  }

  const tab = await chrome.tabs.get(tabId);
  return { id: tab.id, url: tab.url, title: tab.title, status: tab.status };
}

// ══════════════════════════════════════════
//  Downloads & Notifications
// ══════════════════════════════════════════

async function cmdDownload(params, connection = bridgeConnection()) {
  const opts = { url: params.url };
  if (params.filename) opts.filename = params.filename;
  if (params.saveAs !== undefined) opts.saveAs = params.saveAs;
  const downloadId = await chrome.downloads.download(opts);
  return { location: 'device_downloads', clientId: connection.clientId, downloadId };
}

// ══════════════════════════════════════════
//  Protocol-v2 Page primitives
// ══════════════════════════════════════════

function _pageTarget(params) {
  const target = { tabId: Number(params.tabId) };
  if (!target.tabId) throw new Error('No tabId specified');
  if (params.frameId != null) {
    if (!params.expectedDocumentId) throw new Error('Target frame document authorization is required');
    target.documentIds = [String(params.expectedDocumentId)];
  }
  return target;
}

async function _frameDocument(params, pinned = false) {
  const frameId = Number(params.frameId);
  if (!Number.isInteger(frameId) || frameId < 0) throw new Error('Invalid target frame ID');
  const details = {tabId: Number(params.tabId), frameId};
  if (pinned) {
    if (!params.expectedDocumentId) throw new Error('Target frame document authorization is required');
    details.documentId = String(params.expectedDocumentId);
  }
  const frame = await chrome.webNavigation.getFrame(details);
  if (!frame || !frame.documentId || frame.documentLifecycle !== 'active'
      || !/^https?:\/\//i.test(frame.url || '')
      || (pinned && frame.documentId !== details.documentId)) {
    throw new Error('Cannot verify target frame document');
  }
  return {frameId, url: frame.url, documentId: frame.documentId};
}

async function _assertExpectedDomain(params, knownTab) {
  if (params.frameId != null) await _frameDocument(params, true);
  if (!params.expectedDomain) return;
  const tab = knownTab || await chrome.tabs.get(Number(params.tabId));
  let actual = '';
  try {
    actual = (new URL(tab.url || '')).hostname.toLowerCase().replace(/^www\./, '').replace(/\.$/, '');
  } catch (_) { /* handled by mismatch below */ }
  const expected = String(params.expectedDomain).toLowerCase().replace(/^www\./, '').replace(/\.$/, '');
  if (!actual || actual !== expected) {
    throw new Error(`Page origin changed before action (expected ${expected}, got ${actual || 'unknown'})`);
  }
}

function _resolveRefInPage(ref) {
  const esc = (s) => (typeof CSS !== 'undefined' && typeof CSS.escape === 'function')
    ? CSS.escape(s)
    : String(s).replace(/([^\w-])/g, '\\$1');
  const deepQueryAttr = (selector, root = document) => {
    try {
      const direct = root.querySelector ? root.querySelector(selector) : null;
      if (direct) return direct;
    } catch (_) {}
    const q = [root];
    const visited = new Set([root]);
    let shadows = 0;
    while (q.length && shadows < 256) {
      const sc = q.shift();
      for (const n of (sc.querySelectorAll ? sc.querySelectorAll('*') : [])) {
        if (n.shadowRoot && !visited.has(n.shadowRoot)) {
          visited.add(n.shadowRoot);
          shadows += 1;
          try { const hit = n.shadowRoot.querySelector(selector); if (hit) return hit; } catch (_) {}
          q.push(n.shadowRoot);
        }
      }
    }
    return null;
  };
  const reg = document[Symbol.for('tofu.pageRefRegistry')];
  let el = null;
  if (reg && reg.byRef) {
    const entry = reg.byRef.get(ref);
    const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
    if (resolved && resolved.isConnected !== false) el = resolved;
  }
  if (!el) {
    const escaped = String(ref).replace(/\\/g, '\\\\').replace(/"/g, '\\"');
    const legacy = deepQueryAttr(`[data-tofu-ref="${escaped}"]`);
    if (legacy && legacy.isConnected !== false) el = legacy;
  }
  if (!el) {
    return {
      error: `Element ref "${ref}" is no longer in the document. Take a fresh browser_snapshot.`,
      targetCode: 'TARGET_DETACHED',
    };
  }
  const selectorInRoot = (target, rootNode) => {
    const scope = rootNode && typeof rootNode.querySelectorAll === 'function' ? rootNode : document;
    const unique = (sel) => {
      try {
        const list = scope.querySelectorAll(sel);
        return list.length === 1 && list[0] === target;
      } catch (_) {
        return false;
      }
    };
    if (target.id) {
      const byId = '#' + esc(target.id);
      if (unique(byId)) return byId;
    }
    const parts = [];
    let node = target;
    while (node && node.nodeType === 1 && node !== document.documentElement) {
      const tag = node.tagName.toLowerCase();
      if (node.id) {
        const anchor = '#' + esc(node.id);
        const candidate = [anchor, ...parts].join(' > ');
        if (unique(candidate)) return candidate;
      }
      let idx = 1;
      let sib = node.previousElementSibling;
      while (sib) {
        if (sib.tagName === node.tagName) idx += 1;
        sib = sib.previousElementSibling;
      }
      parts.unshift(`${tag}:nth-of-type(${idx})`);
      const candidate = parts.join(' > ');
      if (unique(candidate)) return candidate;
      node = node.parentElement;
    }
    if (scope === document) {
      const full = ['html', ...parts].join(' > ');
      if (unique(full)) return full;
    }
    const fallback = parts.join(' > ');
    return unique(fallback) ? fallback : null;
  };
  // Build a composed shadow-piercing selector chain (`host >>> inner`) when
  // the element lives inside one or more ShadowRoots.
  const segments = [];
  let current = el;
  let depth = 0;
  while (current && depth++ < 32) {
    const rootNode = typeof current.getRootNode === 'function' ? current.getRootNode() : document;
    const isShadow = !!(rootNode && rootNode !== document && rootNode.host);
    const seg = selectorInRoot(current, isShadow ? rootNode : document);
    if (!seg) {
      return {
        error: `Could not derive a unique CSS selector for ref "${ref}" without mutating the page DOM.`,
        targetCode: 'TARGET_NOT_FOUND',
      };
    }
    segments.unshift(seg);
    if (isShadow) {
      current = rootNode.host;
    } else {
      break;
    }
  }
  return segments.length > 1
    ? { selector: segments.join(' >>> '), shadowDom: true }
    : { selector: segments[0] };
}

async function _resolvePageSelector(params) {
  if (params.ref) {
    const results = await chrome.scripting.executeScript({
      target: _pageTarget(params),
      func: _resolveRefInPage,
      args: [String(params.ref)],
    });
    const resolved = results && results[0] && results[0].result;
    if (!resolved) {
      return { error: `Element ref "${params.ref}" could not be resolved.`, targetCode: 'TARGET_DETACHED' };
    }
    return resolved;
  }
  if (params.selector) return { selector: String(params.selector) };
  throw _tofuError('selector or ref is required', 'precheck', { code: 'missing_target' });
}

function _selectorForPageParams(params) {
  if (params.ref) {
    const escaped = String(params.ref).replace(/\\/g, '\\\\').replace(/"/g, '\\"');
    return `[data-tofu-ref="${escaped}"]`;
  }
  if (params.selector) return String(params.selector);
  throw _tofuError('selector or ref is required', 'precheck', { code: 'missing_target' });
}

async function cmdPageState(params) {
  const tab = await chrome.tabs.get(Number(params.tabId));
  const state = {
    tabId: tab.id, url: tab.url || '', title: tab.title || '',
    status: tab.status || '', active: !!tab.active, windowId: tab.windowId,
  };
  if (params.frameId != null) state.frame = await _frameDocument(params);
  return state;
}

function _snapshotPage(maxElements, format, scope, expectedOrigin, includeValues) {
  if (expectedOrigin && location.origin !== expectedOrigin) return {originMismatch: true};
  const source = {url: location.href, title: document.title || ''};
  const compact = format === 'compact';
  const selector = [
    'a[href]', 'button', 'input', 'textarea', 'select',
    '[role="button"]', '[role="link"]', '[contenteditable="true"]', '[contenteditable=""]',
    '[tabindex]:not([tabindex="-1"])',
  ];
  const semanticRoles = new Set([
    'heading', 'button', 'link', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio',
    'option', 'checkbox', 'radio', 'switch', 'combobox', 'textbox', 'searchbox', 'slider', 'spinbutton',
  ]);
  if (compact) {
    selector.push('h1,h2,h3,h4,h5,h6,summary', ...Array.from(semanticRoles, role => '[role~="' + role + '"]'));
  }
  const combinedSelector = selector.join(',');

  const nativeRoles = {a: 'link', button: 'button', summary: 'button', textarea: 'textbox'};
  const inputRoles = {
    button: 'button', submit: 'button', reset: 'button', image: 'button', file: 'button',
    checkbox: 'checkbox', radio: 'radio', range: 'slider', number: 'spinbutton', search: 'searchbox',
  };
  const REG_KEY = Symbol.for('tofu.pageRefRegistry');
  let registry = document[REG_KEY];
  if (!registry || !registry.byRef || typeof registry.byRef.get !== 'function' ||
      !registry.byEl || typeof registry.byEl.get !== 'function') {
    registry = { byRef: new Map(), byEl: new WeakMap() };
    try { document[REG_KEY] = registry; } catch (_) {}
  }
  const elements = [];
  const lines = [];
  const iframes = [];
  const viewport = scope === 'viewport';
  let prefix;
  let next = 1;
  let truncated = false;
  let shadowRootCount = 0;

  function isSensitiveField(el) {
    const t = String(el.type || '').toLowerCase();
    if (t === 'password') return true;
    const ac = String(el.getAttribute('autocomplete') || '').toLowerCase();
    if (ac.includes('password') || ac.includes('cc-') || ac.includes('one-time-code')) return true;
    const nm = String(el.getAttribute('name') || el.id || '').toLowerCase();
    return /(password|passwd|secret|token|cvv|cvc|ssn|credit.?card)/.test(nm);
  }

  function label(el, tag, role, rootNode) {
    const lookupRoot = (rootNode && typeof rootNode.getElementById === 'function') ? rootNode : document;
    const labelledBy = (el.getAttribute('aria-labelledby') || '').match(/\S+/g) || [];
    const references = labelledBy.map(id => lookupRoot.getElementById(id) || document.getElementById(id))
      .filter(Boolean).map(node => node.innerText || node.textContent || '').join(' ').trim();
    const ariaLabel = (el.getAttribute('aria-label') || '').trim();
    const nativeLabel = Array.from(el.labels || [], node => node.innerText || '').join(' ').trim();
    let visible = '';
    if (tag === 'input') {
      if (/^(button|submit|reset)$/.test(el.type)) visible = el.value;
      if (el.type === 'image') visible = el.alt;
    } else if (tag !== 'textarea' && tag !== 'select' && !el.isContentEditable &&
        role !== 'textbox' && role !== 'searchbox') {
      visible = el.innerText || '';
    }
    return (references || ariaLabel || nativeLabel || visible.trim() ||
      el.getAttribute('placeholder') || el.getAttribute('title') || '').replace(/\s+/g, ' ').trim().slice(0, 300);
  }

  // Recursively collect matching elements across document + all open Shadow DOM roots.
  const collected = [];
  const seen = new Set();
  function walkRoot(rootNode, inShadow) {
    if (!rootNode) return;
    let matches = [];
    try { matches = rootNode.querySelectorAll(combinedSelector); } catch (_) {}
    for (const el of matches) {
      if (!seen.has(el)) {
        seen.add(el);
        collected.push({ el, inShadow, rootNode });
      }
    }
    // Discover embedded iframes so the agent knows frame targets immediately.
    let frameEls = [];
    try { frameEls = rootNode.querySelectorAll('iframe'); } catch (_) {}
    for (const fr of frameEls) {
      if (iframes.length >= 25) break;
      const frRect = fr.getBoundingClientRect();
      let sameOrigin = false;
      try { sameOrigin = !!(fr.contentDocument && fr.contentDocument.URL); } catch (_) {}
      iframes.push({
        index: iframes.length,
        src: String(fr.getAttribute('src') || fr.src || '').slice(0, 400),
        name: String(fr.getAttribute('name') || ''),
        title: String(fr.getAttribute('title') || ''),
        id: String(fr.id || ''),
        sameOrigin,
        visible: frRect.width > 0 && frRect.height > 0,
        rect: { x: Math.round(frRect.x), y: Math.round(frRect.y), width: Math.round(frRect.width), height: Math.round(frRect.height) },
      });
    }
    let all = [];
    try { all = rootNode.querySelectorAll('*'); } catch (_) {}
    for (const host of all) {
      if (host.shadowRoot && shadowRootCount < 256) {
        shadowRootCount += 1;
        walkRoot(host.shadowRoot, true);
      }
    }
  }
  walkRoot(document, false);

  for (const { el, inShadow, rootNode } of collected) {
    const rect = el.getBoundingClientRect();
    const tag = el.tagName.toLowerCase();
    const isFileInput = tag === 'input' && String(el.type || '').toLowerCase() === 'file';
    // File inputs are frequently visually hidden behind styled dropzone buttons;
    // keep them addressable in document snapshots.
    if (!isFileInput) {
      if (!rect.width || !rect.height) continue;
      if (viewport && (rect.right <= 0 || rect.bottom <= 0 || rect.left >= innerWidth || rect.top >= innerHeight)) continue;
      const style = getComputedStyle(el);
      if (style.visibility === 'hidden' || style.visibility === 'collapse' ||
          style.display === 'none' || style.opacity === '0') continue;
    } else if (viewport) {
      continue;
    }
    if (lines.length + elements.length >= maxElements) {
      truncated = true;
      break;
    }

    const explicitRole = el.getAttribute('role') || '';
    const declaredRole = explicitRole.trim().split(/\s+/).find(role => semanticRoles.has(role));
    const role = declaredRole || (
      /^h[1-6]$/.test(tag) ? 'heading' :
      tag === 'input' ? inputRoles[el.type] || 'textbox' :
      tag === 'select' ? (el.multiple || el.size > 1 ? 'listbox' : 'combobox') :
      el.isContentEditable ? 'textbox' : Object.hasOwn(nativeRoles, tag) ? nativeRoles[tag] : 'control'
    );
    const name = label(el, tag, role, rootNode);
    const disabled = (typeof el.matches === 'function' && el.matches(':disabled')) || el.getAttribute('aria-disabled') === 'true';
    const required = !!(el.required || el.getAttribute('aria-required') === 'true');
    const invalid = el.getAttribute('aria-invalid') === 'true' || !!(el.validity && !el.validity.valid && el.value);
    const validationMsg = invalid ? String(el.validationMessage || '').slice(0, 120) : '';
    let safeValue;
    if (includeValues && !isSensitiveField(el)) {
      if (tag === 'input' || tag === 'textarea') safeValue = String(el.value || '').slice(0, 200);
      else if (tag === 'select') safeValue = Array.from(el.selectedOptions || [], o => o.text || o.value).join(', ').slice(0, 200);
      else if (el.isContentEditable) safeValue = String(el.innerText || el.textContent || '').trim().slice(0, 200);
    }

    let ref = '';
    if (!compact || role !== 'heading') {
      ref = registry.byEl.get(el) || el.getAttribute('data-tofu-ref') || '';
      if (!ref) {
        prefix ??= 't' + Date.now().toString(36) + '-' + crypto.getRandomValues(new Uint32Array(1))[0].toString(36);
        ref = prefix + '-' + next++;
      }
      registry.byEl.set(el, ref);
      registry.byRef.set(ref, typeof WeakRef === 'function' ? new WeakRef(el) : el);
    }
    if (compact) {
      const control = ref ? ref + ' [' + role + ']' : '[' + role + ']';
      const nativeCheck = tag === 'input' && /^(checkbox|radio)$/.test(el.type);
      const checked = nativeCheck ? String(el.checked) : el.getAttribute('aria-checked');
      const expanded = el.getAttribute('aria-expanded');
      lines.push(control + (name ? ' ' + JSON.stringify(name) : '') +
        (disabled ? ' disabled' : '') +
        (required ? ' required' : '') +
        (invalid ? ' invalid' : '') +
        (inShadow ? ' shadow' : '') +
        (isFileInput ? ' file' : '') +
        (['true', 'false', 'mixed'].includes(checked) ? ' checked=' + checked : '') +
        (['true', 'false'].includes(expanded) ? ' expanded=' + expanded : '') +
        (safeValue !== undefined && safeValue !== '' ? ' value=' + JSON.stringify(safeValue) : ''));
    } else {
      const item = {
        ref, tag, role: explicitRole, text: name, type: el.getAttribute('type') || '',
        href: el.href || '', name: el.getAttribute('name') || '', disabled,
        required, invalid, shadow: inShadow,
        rect: {x: Math.round(rect.x), y: Math.round(rect.y),
               width: Math.round(rect.width), height: Math.round(rect.height)},
      };
      if (validationMsg) item.validationMessage = validationMsg;
      if (safeValue !== undefined) item.value = safeValue;
      elements.push(item);
    }
  }

  const extras = {};
  if (iframes.length) extras.iframes = iframes;
  if (shadowRootCount > 0) extras.shadowRootCount = shadowRootCount;
  if (compact) return {...source, format, scope, text: lines.join('\n'), count: lines.length, truncated, ...extras};
  return {...source, elements, count: elements.length, ...(viewport ? {scope} : {}), truncated, ...extras};
}

async function cmdPageSnapshot(params) {
  const format = params.format ?? 'detailed';
  const scope = params.scope ?? (format === 'compact' ? 'viewport' : 'document');
  if (!['compact', 'detailed'].includes(format)) throw new Error('Invalid snapshot format');
  if (!['viewport', 'document'].includes(scope)) throw new Error('Invalid snapshot scope');

  const tabId = Number(params.tabId);
  const tab = (params && params[_AUTHORIZED_TAB_SYMBOL]) || await chrome.tabs.get(tabId);
  if (tab.url && isProtectedUrl(tab.url)) throw new Error('Cannot snapshot protected page');
  if (!params || !params[_AUTHORIZED_TAB_SYMBOL]) await _assertExpectedDomain(params, tab);
  const frameId = Number(params.frameId ?? 0);
  const expectedOrigin = params.frameId == null && tab.url ? new URL(tab.url).origin : null;
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params), func: _snapshotPage,
    args: [Math.max(1, Math.min(1000, Number(params.maxElements) || 250)), format, scope, expectedOrigin, params.includeValues === true],
  });
  const injection = results && results.length === 1 && results[0];
  const value = injection && injection.result;
  if (!value || value.originMismatch || !value.url || typeof value.title !== 'string' ||
      injection.frameId !== frameId || typeof injection.documentId !== 'string' || !injection.documentId ||
      (params.frameId != null && injection.documentId !== params.expectedDocumentId)) {
    throw new Error('Cannot verify snapshot document identity');
  }
  value.documentIdentity = {tabId, frameId, documentId: injection.documentId};
  const page = {
    tabId, url: tab.url || '', title: tab.title || '', status: tab.status || '',
    active: !!tab.active, windowId: tab.windowId,
  };
  if (params.frameId != null) page.frame = {frameId, url: value.url, documentId: injection.documentId};
  if (frameId === 0) Object.assign(page, {url: value.url, title: value.title});
  return {value, page};
}

function _clickAtPoint(x, y) {
  const deepElementFromPoint = (px, py) => {
    let root = document;
    let hit = null;
    const seen = new Set();
    for (let d = 0; d < 32 && root && typeof root.elementFromPoint === 'function'; d++) {
      const next = root.elementFromPoint(px, py);
      if (!next || next === hit || seen.has(next)) break;
      seen.add(next);
      hit = next;
      if (hit.shadowRoot && typeof hit.shadowRoot.elementFromPoint === 'function') {
        root = hit.shadowRoot;
      } else break;
    }
    return hit;
  };
  const el = deepElementFromPoint(x, y);
  if (!el) return {clicked: false, error: `No element at (${x}, ${y})`};
  const opts = {bubbles: true, cancelable: true, view: window, clientX: x, clientY: y, button: 0};
  const PtrEv = typeof PointerEvent === 'function' ? PointerEvent : MouseEvent;
  el.dispatchEvent(new PtrEv('pointerdown', {...opts, pointerId: 1, pointerType: 'mouse', buttons: 1}));
  el.dispatchEvent(new MouseEvent('mousedown', {...opts, buttons: 1}));
  if (typeof el.focus === 'function') { try { el.focus(); } catch (_) {} }
  el.dispatchEvent(new PtrEv('pointerup', {...opts, pointerId: 1, pointerType: 'mouse', buttons: 0}));
  el.dispatchEvent(new MouseEvent('mouseup', {...opts, buttons: 0}));
  el.dispatchEvent(new MouseEvent('click', {...opts, buttons: 0}));
  return {clicked: true, x, y, tag: el.tagName ? el.tagName.toLowerCase() : '', text: (el.innerText || '').trim().slice(0, 120)};
}

function _dragBetweenPoints(fromX, fromY, toX, toY, steps) {
  const deepElementFromPoint = (px, py) => {
    let root = document;
    let hit = null;
    const seen = new Set();
    for (let d = 0; d < 32 && root && typeof root.elementFromPoint === 'function'; d++) {
      const next = root.elementFromPoint(px, py);
      if (!next || next === hit || seen.has(next)) break;
      seen.add(next);
      hit = next;
      if (hit.shadowRoot && typeof hit.shadowRoot.elementFromPoint === 'function') {
        root = hit.shadowRoot;
      } else break;
    }
    return hit;
  };
  const startEl = deepElementFromPoint(fromX, fromY);
  if (!startEl) return {dragged: false, error: `No element at start (${fromX}, ${fromY})`};
  const n = Math.max(1, Math.min(30, Number(steps) || 10));
  const base = {bubbles: true, cancelable: true, view: window, button: 0};
  const PtrEv = typeof PointerEvent === 'function' ? PointerEvent : MouseEvent;
  startEl.dispatchEvent(new PtrEv('pointerdown', {...base, clientX: fromX, clientY: fromY, pointerId: 1, pointerType: 'mouse', buttons: 1}));
  startEl.dispatchEvent(new MouseEvent('mousedown', {...base, clientX: fromX, clientY: fromY, buttons: 1}));
  let target = startEl;
  for (let i = 1; i <= n; i += 1) {
    const cx = fromX + ((toX - fromX) * i) / n;
    const cy = fromY + ((toY - fromY) * i) / n;
    target = deepElementFromPoint(cx, cy) || target;
    target.dispatchEvent(new PtrEv('pointermove', {...base, clientX: cx, clientY: cy, pointerId: 1, pointerType: 'mouse', buttons: 1}));
    target.dispatchEvent(new MouseEvent('mousemove', {...base, clientX: cx, clientY: cy, buttons: 1}));
  }
  target.dispatchEvent(new PtrEv('pointerup', {...base, clientX: toX, clientY: toY, pointerId: 1, pointerType: 'mouse', buttons: 0}));
  target.dispatchEvent(new MouseEvent('mouseup', {...base, clientX: toX, clientY: toY, buttons: 0}));
  return {dragged: true, from: {x: fromX, y: fromY}, to: {x: toX, y: toY}, steps: n};
}

function _renderSomOverlay(show, maxElements) {
  const ROOT_ID = 'tofu-som-overlay-root';
  const existing = document.getElementById(ROOT_ID);
  if (existing) existing.remove();
  if (!show) return {shown: false, count: 0, marks: []};

  const REG_KEY = Symbol.for('tofu.pageRefRegistry');
  let registry = document[REG_KEY];
  if (!registry || !registry.byRef || typeof registry.byRef.get !== 'function' ||
      !registry.byEl || typeof registry.byEl.get !== 'function') {
    registry = { byRef: new Map(), byEl: new WeakMap() };
    try { document[REG_KEY] = registry; } catch (_) {}
  }
  const root = document.createElement('div');
  root.id = ROOT_ID;
  root.style.cssText = 'position:fixed;inset:0;pointer-events:none;z-index:2147483647;';
  const selector = 'a[href],button,input,textarea,select,[role="button"],[role="link"],[role="tab"],[role="combobox"],[contenteditable="true"],[tabindex]:not([tabindex="-1"])';
  const allEls = [];
  const seenSom = new Set();
  const walkSom = (rootNode, budget) => {
    if (!rootNode || budget.n > 256) return;
    try {
      for (const el of rootNode.querySelectorAll(selector)) {
        if (!seenSom.has(el)) { seenSom.add(el); allEls.push(el); }
      }
      for (const host of rootNode.querySelectorAll('*')) {
        if (host.shadowRoot) { budget.n += 1; walkSom(host.shadowRoot, budget); }
      }
    } catch (_) {}
  };
  walkSom(document, { n: 0 });
  const marks = [];
  let idx = 1;
  let prefix = null;
  for (const el of allEls) {
    if (marks.length >= maxElements) break;
    const rect = el.getBoundingClientRect();
    if (rect.width < 4 || rect.height < 4) continue;
    if (rect.right <= 0 || rect.bottom <= 0 || rect.left >= innerWidth || rect.top >= innerHeight) continue;
    const st = getComputedStyle(el);
    if (st.visibility === 'hidden' || st.display === 'none' || st.opacity === '0') continue;
    let ref = registry.byEl.get(el) || el.getAttribute('data-tofu-ref') || '';
    if (!ref) {
      prefix ??= 'som' + Date.now().toString(36);
      ref = prefix + '-' + idx;
    }
    registry.byEl.set(el, ref);
    registry.byRef.set(ref, typeof WeakRef === 'function' ? new WeakRef(el) : el);
    const box = document.createElement('div');
    box.style.cssText = `position:fixed;left:${Math.round(rect.left)}px;top:${Math.round(rect.top)}px;width:${Math.round(rect.width)}px;height:${Math.round(rect.height)}px;border:1.5px solid #ff3b30;box-sizing:border-box;pointer-events:none;`;
    const badge = document.createElement('span');
    badge.textContent = String(idx);
    badge.style.cssText = 'position:absolute;left:-1px;top:-14px;background:#ff3b30;color:#fff;font:700 11px/13px monospace;padding:0 3px;border-radius:2px;';
    box.appendChild(badge);
    root.appendChild(box);
    marks.push({
      mark: idx,
      ref,
      tag: el.tagName.toLowerCase(),
      text: (el.getAttribute('aria-label') || el.innerText || el.getAttribute('placeholder') || '').replace(/\s+/g, ' ').trim().slice(0, 80),
      cx: Math.round(rect.left + rect.width / 2),
      cy: Math.round(rect.top + rect.height / 2),
    });
    idx += 1;
  }
  document.documentElement.appendChild(root);
  if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
    window.addEventListener('pagehide', () => {
      const node = document.getElementById(ROOT_ID);
      if (node) node.remove();
    }, { once: true });
  }
  return {shown: true, count: marks.length, marks};
}

async function cmdPageSomOverlay(params) {
  const tabId = Number(params.tabId);
  const tab = await chrome.tabs.get(tabId);
  if (tab.url && isProtectedUrl(tab.url)) throw new Error('Cannot annotate protected page');
  await _assertExpectedDomain(params, tab);
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    func: _renderSomOverlay,
    args: [params.show !== false, Math.max(1, Math.min(250, Number(params.maxElements) || 100))],
  });
  const value = results && results[0] && results[0].result;
  return {value: value || {shown: false, count: 0, marks: []}, page: await cmdPageState(params)};
}

async function cmdPageClick(params) {
  await _assertExpectedDomain(params);
  const button = params.button || (params.rightClick ? 'right' : 'left');
  const clickCount = Math.max(1, Math.min(3, Number(params.clickCount) || 1));
  if (!params.ref && !params.selector && typeof params.x === 'number' && typeof params.y === 'number') {
    const tabId = Number(params.tabId);
    const tab = await chrome.tabs.get(tabId);
    if (tab.url && isProtectedUrl(tab.url)) {
      throw _tofuError(`Cannot interact with protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
    }
    if (params.frameId == null) {
      try {
        const buttons = button === 'right' ? 2 : (button === 'middle' ? 4 : 1);
        await _cdpRun(tabId, async (target) => {
          await chrome.debugger.sendCommand(target, 'Input.dispatchMouseEvent',
            { type: 'mouseMoved', x: params.x, y: params.y });
          for (let c = 1; c <= clickCount; c += 1) {
            await chrome.debugger.sendCommand(target, 'Input.dispatchMouseEvent',
              { type: 'mousePressed', x: params.x, y: params.y, button, buttons, clickCount: c });
            await new Promise(r => setTimeout(r, 25));
            await chrome.debugger.sendCommand(target, 'Input.dispatchMouseEvent',
              { type: 'mouseReleased', x: params.x, y: params.y, button, buttons: 0, clickCount: c });
          }
        });
        return {
          value: { clicked: true, trusted: true, x: params.x, y: params.y, button, clickCount },
          page: await cmdPageState(params),
        };
      } catch (cdpErr) {
        console.warn('[Bridge] CDP coordinate click failed, falling back to synthetic events:', cdpErr && cdpErr.message);
      }
    }
    const results = await chrome.scripting.executeScript({
      target: _pageTarget(params),
      world: 'MAIN',
      func: _clickAtPoint,
      args: [params.x, params.y],
    });
    const result = results && results[0] && results[0].result;
    return {value: result || {clicked: false}, page: await cmdPageState(params)};
  }
  const result = await cmdClickElement(Object.assign({}, params, { button, clickCount }));
  return {value: result, page: await cmdPageState(params)};
}

function _findCheckableSelectorInPage(textQuery) {
  const norm = (s) => String(s || '').replace(/\s+/g, ' ').trim().toLowerCase();
  const needle = norm(textQuery);
  if (!needle) return { error: 'text is required', targetCode: 'TARGET_NOT_FOUND' };
  const esc = (s) => (typeof CSS !== 'undefined' && typeof CSS.escape === 'function')
    ? CSS.escape(s)
    : String(s).replace(/([^\w-])/g, '\\$1');
  const selectorInRoot = (target, rootNode) => {
    const scope = rootNode && typeof rootNode.querySelectorAll === 'function' ? rootNode : document;
    const unique = (sel) => {
      try {
        const list = scope.querySelectorAll(sel);
        return list.length === 1 && list[0] === target;
      } catch (_) { return false; }
    };
    if (target.id) {
      const byId = '#' + esc(target.id);
      if (unique(byId)) return byId;
    }
    const parts = [];
    let node = target;
    while (node && node.nodeType === 1 && node !== document.documentElement) {
      const tag = node.tagName.toLowerCase();
      if (node.id) {
        const cand = ['#' + esc(node.id), ...parts].join(' > ');
        if (unique(cand)) return cand;
      }
      let idx = 1;
      let sib = node.previousElementSibling;
      while (sib) {
        if (sib.tagName === node.tagName) idx += 1;
        sib = sib.previousElementSibling;
      }
      parts.unshift(`${tag}:nth-of-type(${idx})`);
      const cand = parts.join(' > ');
      if (unique(cand)) return cand;
      node = node.parentElement;
    }
    return scope === document ? ['html', ...parts].join(' > ') : parts.join(' > ');
  };
  const uniqueSelectorFor = (el) => {
    const segments = [];
    let cur = el;
    let depth = 0;
    while (cur && depth++ < 32) {
      const rootNode = typeof cur.getRootNode === 'function' ? cur.getRootNode() : document;
      const isShadow = !!(rootNode && rootNode !== document && rootNode.host);
      segments.unshift(selectorInRoot(cur, isShadow ? rootNode : document));
      if (isShadow) cur = rootNode.host;
      else break;
    }
    return segments.join(' >>> ');
  };
  const labelFor = (el) => {
    const parts = [];
    if (el.getAttribute('aria-label')) parts.push(el.getAttribute('aria-label'));
    const rootNode = typeof el.getRootNode === 'function' ? el.getRootNode() : document;
    const lb = (el.getAttribute('aria-labelledby') || '').match(/\S+/g) || [];
    for (const id of lb) {
      const n = (rootNode && typeof rootNode.getElementById === 'function' && rootNode.getElementById(id))
        || (document.getElementById && document.getElementById(id));
      if (n) parts.push(n.innerText || n.textContent || '');
    }
    if (el.labels && el.labels.length) {
      for (const l of el.labels) parts.push(l.innerText || l.textContent || '');
    }
    const wrap = el.closest && el.closest('label');
    if (wrap) parts.push(wrap.innerText || wrap.textContent || '');
    parts.push(el.innerText || el.textContent || '');
    return norm(parts.join(' '));
  };
  const sel = 'input[type="checkbox"],input[type="radio"],[role="checkbox"],[role="radio"],[role="switch"],label';
  const candidates = [];
  const seen = new Set();
  const queue = [document];
  const visited = new Set([document]);
  let shadows = 0;
  while (queue.length && shadows < 256) {
    const scope = queue.shift();
    try {
      for (const el of scope.querySelectorAll(sel)) {
        if (!seen.has(el)) { seen.add(el); candidates.push(el); }
      }
    } catch (_) {}
    try {
      for (const node of scope.querySelectorAll('*')) {
        if (node.shadowRoot && !visited.has(node.shadowRoot)) {
          visited.add(node.shadowRoot);
          shadows += 1;
          queue.push(node.shadowRoot);
        }
      }
    } catch (_) {}
  }
  let partial = null;
  for (const el of candidates) {
    const text = labelFor(el);
    if (!text) continue;
    if (text === needle) return { selector: uniqueSelectorFor(el) };
    if (!partial && text.includes(needle)) partial = el;
  }
  if (partial) return { selector: uniqueSelectorFor(partial) };
  return { error: `Checkable control not found matching text: ${textQuery}`, targetCode: 'TARGET_NOT_FOUND' };
}

async function cmdPageCheck(params) {
  const tabId = Number(params.tabId);
  if (!tabId) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  const tab = await chrome.tabs.get(tabId);
  if (tab.url && isProtectedUrl(tab.url)) {
    throw _tofuError(`Cannot interact with protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  }
  if (_isOwnServerTab(tab)) {
    throw _tofuError('Cannot interact with the Tofu client tab', 'precheck', { code: 'own_server_tab_protected' });
  }
  await _assertExpectedDomain(params, tab);

  if (params.ref) {
    // Execute ref-based check directly in ISOLATED world against the ref registry.
    const results = await chrome.scripting.executeScript({
      target: _pageTarget(params),
      func: _pageInteraction,
      args: ['_setChecked', [null, params.forwardTarget || null,
             params.checked !== false, params.scrollTo !== false, String(params.ref)]],
    });
    const value = (results && results[0] && results[0].result) || {
      applied: false, checked: false, error: 'No result from script',
    };
    return { value, page: await cmdPageState(params) };
  }

  let resolved;
  if (params.selector) {
    resolved = { selector: String(params.selector) };
  } else if (params.text) {
    const found = await chrome.scripting.executeScript({
      target: _pageTarget(params),
      func: _findCheckableSelectorInPage,
      args: [String(params.text)],
    });
    resolved = (found && found[0] && found[0].result) || {
      error: `Checkable control not found matching text: ${params.text}`,
      targetCode: 'TARGET_NOT_FOUND',
    };
  } else {
    throw _tofuError('selector, ref, or text is required', 'precheck', { code: 'missing_target' });
  }

  if (resolved.error) {
    return {
      value: { applied: false, checked: false, error: resolved.error, targetCode: resolved.targetCode || 'TARGET_NOT_FOUND' },
      page: await cmdPageState(params),
    };
  }

  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    world: 'MAIN',
    func: _pageInteraction,
    args: ['_setChecked', [resolved.selector, params.forwardTarget || null,
           params.checked !== false, params.scrollTo !== false, null]],
  });
  const value = (results && results[0] && results[0].result) || {
    applied: false, checked: false, error: 'No result from script',
  };
  return { value, page: await cmdPageState(params) };
}

async function cmdPageDrag(params) {
  const tab = await chrome.tabs.get(Number(params.tabId));
  if (tab.url && isProtectedUrl(tab.url)) throw new Error(`Cannot interact with protected page: ${tab.url}`);
  await _assertExpectedDomain(params, tab);
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    world: 'MAIN',
    func: _dragBetweenPoints,
    args: [Number(params.fromX), Number(params.fromY), Number(params.toX), Number(params.toY), Number(params.steps) || 10],
  });
  const result = results && results[0] && results[0].result;
  return {value: result || {dragged: false}, page: await cmdPageState(params)};
}

function _prepareFillTargetInPage(selector, ref, clearFirst, textFallback, applyDirect) {
  const deepQuery = (sel) => {
    if (!sel) return null;
    const raw = String(sel).trim();
    if (raw.includes('>>>')) {
      const parts = raw.split('>>>').map(s => s.trim()).filter(Boolean);
      let cur = document;
      for (let i = 0; i < parts.length; i++) {
        if (!cur) return null;
        let hit = null;
        try { hit = cur.querySelector(parts[i]); } catch (_) {}
        if (!hit) return null;
        cur = (i < parts.length - 1 && hit.shadowRoot) ? hit.shadowRoot : hit;
      }
      return cur;
    }
    try {
      const direct = document.querySelector(raw);
      if (direct) return direct;
    } catch (_) { return null; }
    const q = [document];
    let shadows = 0;
    while (q.length && shadows < 256) {
      const sc = q.shift();
      for (const n of sc.querySelectorAll('*')) {
        if (n.shadowRoot) {
          shadows += 1;
          try { const hit = n.shadowRoot.querySelector(raw); if (hit) return hit; } catch (_) {}
          q.push(n.shadowRoot);
        }
      }
    }
    return null;
  };
  let el = null;
  if (ref) {
    const reg = document[Symbol.for('tofu.pageRefRegistry')];
    const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
    const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
    if (resolved && resolved.isConnected !== false) el = resolved;
    else {
      const escaped = String(ref).replace(/\\/g, '\\\\').replace(/"/g, '\\"');
      el = deepQuery(`[data-tofu-ref="${escaped}"]`);
    }
  } else if (selector) {
    el = deepQuery(selector);
  }
  if (!el) {
    return ref
      ? { error: `Element ref "${ref}" is no longer in the document. Take a fresh browser_snapshot.`, targetCode: 'TARGET_DETACHED' }
      : { error: `Element not found: ${selector}`, targetCode: 'TARGET_NOT_FOUND' };
  }
  let target = el;
  const tag0 = target.tagName ? target.tagName.toLowerCase() : '';
  if (tag0 !== 'input' && tag0 !== 'textarea' && !target.isContentEditable) {
    const inner = target.querySelector && target.querySelector('input:not([type="hidden"]),textarea,[contenteditable="true"],[contenteditable=""]');
    if (inner) target = inner;
  }
  const tag = target.tagName ? target.tagName.toLowerCase() : '';
  const isEditable = tag === 'input' || tag === 'textarea' || !!target.isContentEditable ||
    target.getAttribute('role') === 'textbox' || target.getAttribute('role') === 'searchbox';
  if (!isEditable) {
    return { error: `Target <${tag}> is not editable`, targetCode: 'TARGET_NOT_EDITABLE' };
  }
  if (target.disabled || target.readOnly || target.getAttribute('aria-disabled') === 'true') {
    return { error: 'Target element is disabled or read-only', targetCode: 'TARGET_DISABLED' };
  }
  if (typeof target.scrollIntoView === 'function') {
    target.scrollIntoView({ behavior: 'instant', block: 'center', inline: 'center' });
  }
  const rect = target.getBoundingClientRect();
  target.focus();
  if (clearFirst) {
    if (target.isContentEditable) {
      const sel = window.getSelection && window.getSelection();
      if (sel) {
        const range = document.createRange();
        range.selectNodeContents(target);
        sel.removeAllRanges();
        sel.addRange(range);
      }
      try { document.execCommand('delete', false); } catch (_) { target.textContent = ''; }
      if (target.textContent) target.textContent = '';
      target.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'deleteContentBackward' }));
    } else {
      const proto = tag === 'textarea' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
      const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
      if (setter) setter.call(target, '');
      else target.value = '';
      target.dispatchEvent(new Event('input', { bubbles: true }));
    }
  } else if (!target.isContentEditable && typeof target.setSelectionRange === 'function') {
    try { const len = String(target.value || '').length; target.setSelectionRange(len, len); } catch (_) {}
  } else if (target.isContentEditable) {
    const sel = window.getSelection && window.getSelection();
    if (sel) {
      const range = document.createRange();
      range.selectNodeContents(target);
      range.collapse(false);
      sel.removeAllRanges();
      sel.addRange(range);
    }
  }
  if (applyDirect) {
    const txt = String(textFallback == null ? '' : textFallback);
    if (target.isContentEditable) {
      let inserted = false;
      try { inserted = document.execCommand('insertText', false, txt); } catch (_) {}
      if (!inserted) {
        target.textContent = clearFirst ? txt : (String(target.textContent || '') + txt);
      }
      target.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: txt }));
      target.dispatchEvent(new Event('change', { bubbles: true }));
    } else {
      const nextVal = clearFirst ? txt : (String(target.value || '') + txt);
      const proto = tag === 'textarea' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
      const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
      if (setter) setter.call(target, nextVal);
      else target.value = nextVal;
      target.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: txt }));
      target.dispatchEvent(new Event('change', { bubbles: true }));
    }
    return {
      ok: true, appliedDirect: true, tag, isContentEditable: !!target.isContentEditable,
      length: target.isContentEditable ? String(target.textContent || '').length : String(target.value || '').length,
    };
  }
  return {
    ok: true, tag, isContentEditable: !!target.isContentEditable,
    x: rect.left + rect.width / 2, y: rect.top + rect.height / 2,
  };
}

async function cmdPageFill(params) {
  await _assertExpectedDomain(params);
  const tabId = Number(params.tabId);
  if (!tabId) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  const tab = await chrome.tabs.get(tabId);
  if (tab.url && isProtectedUrl(tab.url)) {
    throw _tofuError(`Cannot interact with protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  }
  if (!params.ref && !params.selector) {
    throw _tofuError('selector or ref is required', 'precheck', { code: 'missing_target' });
  }
  const text = String(params.value != null ? params.value : (params.text != null ? params.text : ''));
  const clearFirst = params.append === true ? false : (params.clearFirst !== false);
  const pressEnter = params.pressEnter === true;

  // Prefer trusted CDP Input.insertText on top-frame (works natively on React, Vue,
  // ProseMirror, Slate, Quill, Monaco, OpenReview editors, and Shadow DOM!).
  if (params.frameId == null) {
    const prepResults = await chrome.scripting.executeScript({
      target: _pageTarget(params),
      func: _prepareFillTargetInPage,
      args: [params.selector || null, params.ref || null, clearFirst, text, false],
    });
    const prep = prepResults && prepResults[0] && prepResults[0].result;
    if (!prep) {
      return { value: { success: false, error: 'Failed to prepare fill target' }, page: await cmdPageState(params) };
    }
    if (prep.error) {
      return { value: { success: false, error: prep.error, targetCode: prep.targetCode }, page: await cmdPageState(params) };
    }
    let cdpOk = false;
    let textInserted = false;
    const dispatchShadowChange = () => chrome.scripting.executeScript({
      target: _pageTarget(params),
      func: () => {
        // Resolve deep focused leaf across open ShadowRoots before dispatching 'change'.
        let el = document.activeElement;
        let guard = 0;
        while (el && el.shadowRoot && el.shadowRoot.activeElement && guard++ < 32) {
          el = el.shadowRoot.activeElement;
        }
        if (el) el.dispatchEvent(new Event('change', { bubbles: true }));
      },
    });
    try {
      await _cdpRun(tabId, async (target) => {
        if (text.length > 0) {
          await chrome.debugger.sendCommand(target, 'Input.insertText', { text });
        }
        textInserted = true;
        if (pressEnter) {
          await chrome.debugger.sendCommand(target, 'Input.dispatchKeyEvent',
            { type: 'keyDown', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13, text: '\r' });
          await chrome.debugger.sendCommand(target, 'Input.dispatchKeyEvent',
            { type: 'keyUp', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13 });
        }
      });
      await dispatchShadowChange().catch(() => {});
      cdpOk = true;
    } catch (cdpErr) {
      if (textInserted) {
        // Input.insertText already mutated the control; never run direct DOM
        // fill fallback (which would duplicate text when append=true).
        if (pressEnter) {
          await cmdKeyboardInput({ tabId, frameId: params.frameId, keys: 'Enter' }).catch(() => {});
        }
        await dispatchShadowChange().catch(() => {});
        cdpOk = true;
      } else {
        console.warn('[Bridge] CDP insertText failed, falling back to direct DOM fill:', cdpErr && cdpErr.message);
      }
    }
    if (cdpOk) {
      return {
        value: { success: true, trusted: true, tag: prep.tag, isContentEditable: prep.isContentEditable, length: text.length },
        page: await cmdPageState(params),
      };
    }
  }

  // Fallback (subframe or CDP unavailable): direct ISOLATED-world DOM fill (still pierces Shadow DOM & contenteditable!).
  const directRes = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    func: _prepareFillTargetInPage,
    args: [params.selector || null, params.ref || null, clearFirst, text, true],
  });
  const direct = directRes && directRes[0] && directRes[0].result;
  if (!direct || direct.error) {
    return {
      value: { success: false, error: (direct && direct.error) || 'Fill failed', targetCode: direct && direct.targetCode },
      page: await cmdPageState(params),
    };
  }
  if (pressEnter) {
    await cmdKeyboardInput({ tabId, frameId: params.frameId, keys: 'Enter' }).catch(() => {});
  }
  return {
    value: { success: true, trusted: false, tag: direct.tag, isContentEditable: direct.isContentEditable, length: direct.length },
    page: await cmdPageState(params),
  };
}

async function cmdPagePress(params) {
  await _assertExpectedDomain(params);
  const result = await cmdKeyboardInput(Object.assign({}, params));
  return {value: result, page: await cmdPageState(params)};
}

async function cmdPageSelect(params) {
  const tab = await chrome.tabs.get(Number(params.tabId));
  if (tab.url && isProtectedUrl(tab.url)) {
    throw _tofuError(`Cannot interact with protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  }
  await _assertExpectedDomain(params, tab);
  if (!params.ref && !params.selector) {
    throw _tofuError('selector or ref is required', 'precheck', { code: 'missing_target' });
  }
  const timeoutMs = Math.max(500, Math.min(10000, Number(params.timeoutMs) || 4000));
  const optionVal = params.value != null
    ? params.value
    : (params.label != null ? params.label : (params.option != null ? params.option : params.optionText));
  // Run in ISOLATED world so WeakRef refs & Shadow DOM resolve natively without DOM pollution!
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    awaitPromise: true,
    func: _pageInteraction,
    args: ['_selectOptionAsync', [
      params.selector || null,
      params.forwardTarget || null,
      optionVal,
      params.exact === true,
      timeoutMs,
      params.ref || null,
      params.searchText != null ? String(params.searchText) : null,
    ]],
  });
  const result = results && results[0] && results[0].result;
  if (!result || result.error || result.selected === false) {
    throw _tofuError(
      (result && result.error) || 'Failed to select option',
      'precheck',
      { code: (result && result.targetCode) || 'select_failed', page: await cmdPageState(params).catch(() => null) },
    );
  }
  // Keep backward-compatible `selected` array field alongside rich `value`/`text`.
  const normalized = Object.assign({}, result, {
    selected: Array.isArray(result.values) ? result.values : [result.value != null ? result.value : result.text],
  });
  return { value: normalized, page: await cmdPageState(params) };
}

async function _cdpPageExecute(tabId, rawScript, execArgs) {
  const argsJson = JSON.stringify(JSON.stringify(execArgs));
  const serializer = `((v)=>{const s=new WeakSet();const f=(x,d)=>{if(x===undefined)return null;if(x===null||typeof x==='boolean'||typeof x==='string')return typeof x==='string'&&x.length>200000?x.slice(0,200000)+'…[truncated]':x;if(typeof x==='number')return Number.isFinite(x)?x:String(x);if(typeof x==='bigint')return x.toString();if(typeof x==='function')return '[Function'+(x.name?' '+x.name:'')+']';if(x instanceof Error)return{name:x.name,message:x.message,stack:String(x.stack||'').slice(0,1200)};if(x instanceof Date)return x.toISOString();if(x instanceof RegExp)return String(x);if(typeof Node!=='undefined'&&x instanceof Node)return{__node:(x.tagName||x.nodeName||'node').toLowerCase(),id:x.id||undefined,text:String(x.innerText||x.textContent||'').trim().slice(0,200)};if(d>=8)return String(x);if(typeof x==='object'){if(s.has(x))return '[Circular]';s.add(x);if(Array.isArray(x))return x.slice(0,500).map(i=>f(i,d+1));if(x instanceof Set)return Array.from(x).slice(0,500).map(i=>f(i,d+1));if(x instanceof Map)return Object.fromEntries(Array.from(x.entries()).slice(0,200).map(([k,val])=>[String(k),f(val,d+1)]));const o={};let n=0;for(const k of Object.keys(x)){if(++n>200)break;try{o[k]=f(x[k],d+1);}catch{o[k]='[Unreadable]';}}return o;}return String(x);};return f(v,0);})`;
  // Wrap execution inside try/catch so runtime SyntaxErrors (e.g. JSON.parse)
  // return `{ __runtimeErr: true }` instead of surfacing as exceptionDetails —
  // guaranteeing compile-time syntax fallback NEVER re-executes side effects.
  const exprSource = `((async (args) => { "use strict"; try { const __r = await (\n${rawScript}\n); return { __ok: true, value: ${serializer}(__r) }; } catch (__e) { return { __runtimeErr: true, code: (__e && __e.name) || 'Error', message: (__e && __e.message) || String(__e), stack: String((__e && __e.stack) || __e || '').slice(0, 1500) }; } })(JSON.parse(${argsJson})))`;
  const bodySource = `((async (args) => { "use strict"; try { const __r = await (async () => {\n${rawScript}\n})(); return { __ok: true, value: ${serializer}(__r) }; } catch (__e) { return { __runtimeErr: true, code: (__e && __e.name) || 'Error', message: (__e && __e.message) || String(__e), stack: String((__e && __e.stack) || __e || '').slice(0, 1500) }; } })(JSON.parse(${argsJson})))`;

  return _cdpRun(tabId, async (target) => {
    const evalOnce = async (expression) => chrome.debugger.sendCommand(target, 'Runtime.evaluate', {
      expression,
      returnByValue: true,
      awaitPromise: true,
      userGesture: false,
    });
    const describeException = (ex) => {
      const remote = ex && ex.exception;
      const desc = (remote && remote.description) || (ex && ex.text) || 'Uncaught exception';
      const firstLine = String(desc).split('\n')[0] || 'Uncaught exception';
      const isSyntax = /SyntaxError/i.test(firstLine) || (remote && remote.className === 'SyntaxError');
      return {
        isSyntax,
        code: (remote && remote.className) || (isSyntax ? 'SyntaxError' : 'Error'),
        message: firstLine,
        stack: String(desc).slice(0, 1500),
      };
    };

    // Compile-only probe via Runtime.compileScript separates parse failures from
    // execution cleanly on real Chrome before invoking any user code.
    let useBodyForm = false;
    try {
      const compiled = await chrome.debugger.sendCommand(target, 'Runtime.compileScript', {
        expression: exprSource,
        sourceURL: '',
        persistScript: false,
      });
      if (compiled && compiled.exceptionDetails) {
        useBodyForm = true;
      }
    } catch (_) {
      // Fall back to in-expression compile vs runtime separation below.
    }

    let resp = await evalOnce(useBodyForm ? bodySource : exprSource);
    if (!useBodyForm && resp && resp.exceptionDetails) {
      const info = describeException(resp.exceptionDetails);
      if (info.isSyntax) {
        // Compile-time syntax failure in expression form: zero statements ran.
        resp = await evalOnce(bodySource);
        if (resp && resp.exceptionDetails) {
          const info2 = describeException(resp.exceptionDetails);
          return {
            __error: true,
            phase: info2.isSyntax ? 'compile' : 'runtime',
            code: info2.code,
            message: info2.message,
            stack: info2.stack,
          };
        }
      } else {
        return {
          __error: true,
          phase: 'runtime',
          code: info.code,
          message: info.message,
          stack: info.stack,
        };
      }
    } else if (resp && resp.exceptionDetails) {
      const info = describeException(resp.exceptionDetails);
      return {
        __error: true,
        phase: info.isSyntax ? 'compile' : 'runtime',
        code: info.code,
        message: info.message,
        stack: info.stack,
      };
    }

    const r = resp && resp.result;
    const rawVal = (r && Object.prototype.hasOwnProperty.call(r, 'value'))
      ? r.value
      : (r && r.unserializableValue != null ? String(r.unserializableValue) : null);
    if (rawVal && typeof rawVal === 'object' && rawVal.__runtimeErr) {
      return {
        __error: true,
        phase: 'runtime',
        code: rawVal.code || 'Error',
        message: rawVal.message || 'Uncaught exception',
        stack: rawVal.stack || '',
      };
    }
    const val = (rawVal && typeof rawVal === 'object' && rawVal.__ok) ? rawVal.value : rawVal;
    return { __ok: true, value: val, world: 'MAIN_CDP' };
  }, 'page_execute');
}

async function cmdPageExecute(params) {
  const rawScript = params.code != null
    ? String(params.code)
    : (params.expression != null ? String(params.expression) : '');
  if (!rawScript.trim()) {
    throw _tofuError('No code or expression specified', 'precheck', { code: 'missing_script' });
  }
  const tabId = Number(params.tabId);
  if (!tabId) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  const tab = await chrome.tabs.get(tabId);
  if (tab.url && isProtectedUrl(tab.url)) {
    throw _tofuError(`Cannot execute on protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  }
  await _assertExpectedDomain(params, tab);
  const execArgs = params.args == null ? {} : params.args;

  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    world: 'MAIN',
    func: _executePageScript,
    args: [rawScript, execArgs],
  });
  let outcome = results && results[0] && results[0].result;
  let world = 'MAIN';

  if (outcome && outcome.__cspBlocked) {
    // Page CSP forbids new Function/eval in MAIN world. CDP Runtime.evaluate
    // runs in MAIN world and bypasses page CSP completely.
    if (params.frameId == null) {
      try {
        outcome = await _cdpPageExecute(tabId, rawScript, execArgs);
        world = 'MAIN_CDP';
      } catch (cdpErr) {
        const page = await cmdPageState(params).catch(() => null);
        throw _tofuError(
          `Page Content Security Policy blocks eval/new Function and Chrome DevTools Protocol could not attach (${cdpErr && cdpErr.message ? cdpErr.message : String(cdpErr)}). Close DevTools on this tab or use browser_snapshot / browser_extract_text instead.`,
          'compile',
          { code: 'csp_blocked', page },
        );
      }
    } else {
      const page = await cmdPageState(params).catch(() => null);
      throw _tofuError(
        `Iframe Content Security Policy blocks eval/new Function: ${outcome.message || 'unsafe-eval forbidden'}`,
        'compile',
        { code: 'csp_blocked', page },
      );
    }
  }

  const page = await cmdPageState(params).catch(() => null);
  if (!outcome) {
    throw _tofuError('Page script returned no result', 'runtime', { code: 'empty_result', page });
  }
  if (outcome.__error) {
    throw _tofuError(
      outcome.message || 'Page execution failed',
      outcome.phase || 'runtime',
      { code: outcome.code || 'Error', stack: outcome.stack || '', page },
    );
  }
  return {
    value: outcome.__ok ? outcome.value : outcome,
    world,
    page,
  };
}

async function _executePageScript(script, args) {
  const serialize = (input) => {
    const seen = new WeakSet();
    const walk = (x, depth) => {
      if (x === undefined) return null;
      if (x === null || typeof x === 'boolean') return x;
      if (typeof x === 'string') return x.length > 200000 ? x.slice(0, 200000) + '…[truncated]' : x;
      if (typeof x === 'number') return Number.isFinite(x) ? x : String(x);
      if (typeof x === 'bigint') return x.toString();
      if (typeof x === 'function') return '[Function' + (x.name ? ' ' + x.name : '') + ']';
      if (x instanceof Error) return { name: x.name, message: x.message, stack: String(x.stack || '').slice(0, 1200) };
      if (x instanceof Date) return x.toISOString();
      if (x instanceof RegExp) return String(x);
      if (typeof Node !== 'undefined' && x instanceof Node) {
        return {
          __node: (x.tagName || x.nodeName || 'node').toLowerCase(),
          id: x.id || undefined,
          text: String(x.innerText || x.textContent || '').trim().slice(0, 200),
        };
      }
      if (depth >= 8) return String(x);
      if (typeof x === 'object') {
        if (seen.has(x)) return '[Circular]';
        seen.add(x);
        if (Array.isArray(x)) return x.slice(0, 500).map(item => walk(item, depth + 1));
        if (x instanceof Set) return Array.from(x).slice(0, 500).map(item => walk(item, depth + 1));
        if (x instanceof Map) {
          return Object.fromEntries(Array.from(x.entries()).slice(0, 200).map(([k, v]) => [String(k), walk(v, depth + 1)]));
        }
        const out = {};
        let count = 0;
        for (const k of Object.keys(x)) {
          if (++count > 200) break;
          try { out[k] = walk(x[k], depth + 1); } catch (_) { out[k] = '[Unreadable]'; }
        }
        return out;
      }
      return String(x);
    };
    return walk(input, 0);
  };

  const isCspError = (err) => {
    if (!err) return false;
    const msg = String(err.message || err);
    return err.name === 'EvalError' || /Content Security Policy|unsafe-eval|'eval'/i.test(msg);
  };

  const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
  let fn = null;
  try {
    fn = new AsyncFunction('args', `"use strict"; return (\n${script}\n);`);
  } catch (exprErr) {
    if (isCspError(exprErr)) {
      return { __cspBlocked: true, message: exprErr.message || String(exprErr) };
    }
    try {
      fn = new AsyncFunction('args', `"use strict";\n${script}\n`);
    } catch (bodyErr) {
      if (isCspError(bodyErr)) {
        return { __cspBlocked: true, message: bodyErr.message || String(bodyErr) };
      }
      return {
        __error: true,
        phase: 'compile',
        code: (bodyErr && bodyErr.name) || 'SyntaxError',
        message: (bodyErr && bodyErr.message) || (exprErr && exprErr.message) || String(bodyErr),
      };
    }
  }

  try {
    const raw = await fn(args);
    return { __ok: true, value: serialize(raw) };
  } catch (runErr) {
    return {
      __error: true,
      phase: 'runtime',
      code: (runErr && runErr.name) || 'Error',
      message: (runErr && runErr.message) || String(runErr),
      stack: runErr && runErr.stack ? String(runErr.stack).slice(0, 1500) : '',
    };
  }
}

function _uploadPageFile(selector, filesPayload, ref) {
  const deepQuery = (sel) => {
    if (!sel) return null;
    try { const d = document.querySelector(sel); if (d) return d; } catch (_) { return null; }
    const q = [document];
    let shadows = 0;
    while (q.length && shadows < 256) {
      const sc = q.shift();
      for (const n of sc.querySelectorAll('*')) {
        if (n.shadowRoot) {
          shadows += 1;
          try { const h = n.shadowRoot.querySelector(sel); if (h) return h; } catch (_) {}
          q.push(n.shadowRoot);
        }
      }
    }
    return null;
  };
  let target = null;
  if (ref) {
    const reg = document[Symbol.for('tofu.pageRefRegistry')];
    const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
    const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
    if (resolved && resolved.isConnected !== false) target = resolved;
    else {
      const escaped = String(ref).replace(/\\/g, '\\\\').replace(/"/g, '\\"');
      target = deepQuery(`[data-tofu-ref="${escaped}"]`);
    }
  } else if (selector) {
    target = deepQuery(selector);
  }
  if (!target) {
    return { error: ref ? `Element ref "${ref}" detached` : `Element not found: ${selector}`, targetCode: ref ? 'TARGET_DETACHED' : 'TARGET_NOT_FOUND' };
  }
  // Discover hidden <input type="file"> when the target is a dropzone or upload button.
  let input = (target.tagName === 'INPUT' && target.type === 'file') ? target : null;
  if (!input && target.querySelector) {
    input = target.querySelector('input[type="file"]');
  }
  if (!input && target.tagName === 'LABEL' && target.control && target.control.type === 'file') {
    input = target.control;
  }
  if (!input && target.parentElement) {
    input = target.parentElement.querySelector('input[type="file"]');
  }
  if (!input && target.closest) {
    const scope = target.closest('form,section,[data-automation-id],[class*="upload"],[class*="dropzone"]');
    if (scope) {
      const allInputs = scope.querySelectorAll('input[type="file"]');
      if (allInputs.length === 1) input = allInputs[0];
    }
  }

  const transfer = new DataTransfer();
  const uploaded = [];
  for (const item of filesPayload) {
    const binary = atob(String(item.data || ''));
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
    const fname = String(item.filename || 'upload.bin');
    const mime = String(item.mimeType || 'application/octet-stream');
    transfer.items.add(new File([bytes], fname, { type: mime }));
    uploaded.push({ filename: fname, size: bytes.length, type: mime });
  }

  if (input) {
    input.files = transfer.files;
    input.dispatchEvent(new Event('input', { bubbles: true }));
    input.dispatchEvent(new Event('change', { bubbles: true }));
    const first = uploaded[0] || {};
    return {
      uploaded: true, applied: true, count: uploaded.length, method: 'file_input',
      filename: first.filename, size: first.size, type: first.type,
      files: uploaded,
    };
  }

  // Dropzone fallback: synthesize dragenter/dragover/drop carrying DataTransfer files.
  for (const evType of ['dragenter', 'dragover', 'drop']) {
    const ev = new DragEvent(evType, { bubbles: true, cancelable: true, dataTransfer: transfer });
    target.dispatchEvent(ev);
  }
  const first = uploaded[0] || {};
  return {
    uploaded: true, applied: true, count: uploaded.length, method: 'dropzone_event',
    filename: first.filename, size: first.size, type: first.type,
    files: uploaded,
  };
}

async function cmdPageUpload(params) {
  const rawFiles = Array.isArray(params.files) && params.files.length > 0
    ? params.files
    : ((params.data || params.dataBase64 || params.base64)
      ? [{ data: params.data || params.dataBase64 || params.base64, filename: params.filename || 'upload.bin', mimeType: params.mimeType || '' }]
      : []);
  const filesPayload = rawFiles.map((f) => ({
    data: f && (f.data || f.dataBase64 || f.base64) || '',
    filename: (f && f.filename) || 'upload.bin',
    mimeType: (f && f.mimeType) || '',
  }));
  if (!filesPayload.length) {
    throw _tofuError('Upload data is missing', 'precheck', { code: 'invalid_upload' });
  }
  let totalB64 = 0;
  for (const f of filesPayload) {
    const len = String(f && f.data || '').length;
    if (!len) throw _tofuError('Upload file entry has empty data', 'precheck', { code: 'invalid_upload' });
    totalB64 += len;
  }
  if (totalB64 > 28 * 1024 * 1024) {
    throw _tofuError('Upload data exceeds the 20 MB decoded limit', 'precheck', { code: 'invalid_upload' });
  }
  const tab = await chrome.tabs.get(Number(params.tabId));
  if (tab.url && isProtectedUrl(tab.url)) {
    throw _tofuError(`Cannot upload on protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  }
  await _assertExpectedDomain(params, tab);
  if (!params.ref && !params.selector) {
    throw _tofuError('selector or ref is required', 'precheck', { code: 'missing_target' });
  }
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params), func: _uploadPageFile,
    args: [params.selector || null, filesPayload, params.ref || null],
  });
  const result = results && results[0] && results[0].result;
  if (result && result.error) {
    throw _tofuError(result.error, 'precheck', { code: result.targetCode || 'upload_failed', page: await cmdPageState(params).catch(() => null) });
  }
  return {value: result, page: await cmdPageState(params)};
}

// ══════════════════════════════════════════
//  Structured Form Inspection, Atomic Batch Actions, and JS Dialogs (v5.10.0)
// ══════════════════════════════════════════

function _inspectFormInPage(scopeSelector) {
  const REG_KEY = Symbol.for('tofu.pageRefRegistry');
  let registry = document[REG_KEY];
  if (!registry || !registry.byRef || !registry.byEl) {
    registry = { byRef: new Map(), byEl: new WeakMap() };
    try { document[REG_KEY] = registry; } catch (_) {}
  }
  let prefix = null;
  let next = 1;
  const refFor = (el) => {
    let ref = registry.byEl.get(el) || el.getAttribute('data-tofu-ref') || '';
    if (!ref) {
      prefix ??= 'f' + Date.now().toString(36) + '-' + crypto.getRandomValues(new Uint32Array(1))[0].toString(36);
      ref = prefix + '-' + (next++);
    }
    registry.byEl.set(el, ref);
    registry.byRef.set(ref, typeof WeakRef === 'function' ? new WeakRef(el) : el);
    return ref;
  };
  const isSensitive = (el) => {
    const t = String(el.type || '').toLowerCase();
    if (t === 'password') return true;
    const ac = String(el.getAttribute('autocomplete') || '').toLowerCase();
    if (ac.includes('password') || ac.includes('cc-') || ac.includes('one-time-code')) return true;
    const nm = String(el.getAttribute('name') || el.id || '').toLowerCase();
    return /(password|passwd|secret|token|cvv|cvc|ssn|credit.?card)/.test(nm);
  };
  const labelFor = (el, rootNode) => {
    const lookup = (rootNode && typeof rootNode.getElementById === 'function') ? rootNode : document;
    const lb = (el.getAttribute('aria-labelledby') || '').match(/\S+/g) || [];
    const byId = lb.map(id => lookup.getElementById(id) || document.getElementById(id))
      .filter(Boolean).map(n => n.innerText || n.textContent || '').join(' ').trim();
    const aria = String(el.getAttribute('aria-label') || '').trim();
    const native = Array.from(el.labels || [], l => l.innerText || '').join(' ').trim();
    const wrap = el.closest && el.closest('label');
    const wrapText = wrap ? String(wrap.innerText || '').trim() : '';
    const ph = String(el.getAttribute('placeholder') || '').trim();
    return (byId || aria || native || wrapText || ph || el.getAttribute('name') || el.id || '').replace(/\s+/g, ' ').trim().slice(0, 240);
  };

  const FIELD_SEL = 'input:not([type="hidden"]),textarea,select,[contenteditable="true"],[contenteditable=""],[role="textbox"],[role="combobox"],[role="listbox"],[role="checkbox"],[role="radio"],[role="switch"],[role="spinbutton"],[role="slider"]';
  const SUBMIT_SEL = 'button[type="submit"],input[type="submit"],button:not([type])';
  const rootStart = scopeSelector ? (document.querySelector(scopeSelector) || document) : document;
  const fields = [];
  const submits = [];
  const iframes = [];
  const seen = new Set();
  let shadows = 0;

  const walk = (rootNode, inShadow) => {
    if (!rootNode || shadows > 256) return;
    let els = [];
    try { els = rootNode.querySelectorAll(FIELD_SEL); } catch (_) {}
    for (const el of els) {
      if (seen.has(el) || fields.length >= 250) continue;
      seen.add(el);
      const tag = el.tagName.toLowerCase();
      const type = String(el.getAttribute('type') || (tag === 'input' ? 'text' : '')).toLowerCase();
      const isFile = tag === 'input' && type === 'file';
      const rect = el.getBoundingClientRect();
      const st = getComputedStyle(el);
      const visible = rect.width > 0 && rect.height > 0 && st.display !== 'none' && st.visibility !== 'hidden';
      if (!visible && !isFile && type !== 'radio' && type !== 'checkbox') continue;
      const sensitive = isSensitive(el);
      const entry = {
        ref: refFor(el),
        tag,
        type,
        role: el.getAttribute('role') || '',
        name: el.getAttribute('name') || '',
        id: el.id || '',
        label: labelFor(el, rootNode),
        placeholder: el.getAttribute('placeholder') || '',
        required: !!(el.required || el.getAttribute('aria-required') === 'true'),
        disabled: !!(el.disabled || el.getAttribute('aria-disabled') === 'true'),
        readOnly: !!el.readOnly,
        invalid: el.getAttribute('aria-invalid') === 'true' || !!(el.validity && !el.validity.valid && el.value),
        visible,
        shadow: inShadow,
      };
      if (entry.invalid && el.validationMessage) {
        entry.validationMessage = String(el.validationMessage).slice(0, 160);
      }
      if (sensitive) {
        entry.sensitive = true;
      } else if (tag === 'select') {
        entry.value = el.value || '';
        entry.multiple = !!el.multiple;
        entry.options = Array.from(el.options || []).slice(0, 40).map(o => ({
          value: o.value, text: String(o.text || '').trim().slice(0, 120), selected: !!o.selected,
        }));
      } else if (tag === 'input' && (type === 'checkbox' || type === 'radio')) {
        entry.checked = !!el.checked;
        entry.value = el.value || '';
      } else if (el.getAttribute('aria-checked') != null) {
        entry.checked = el.getAttribute('aria-checked') === 'true';
      } else if (isFile) {
        entry.accept = el.getAttribute('accept') || '';
        entry.multiple = !!el.multiple;
      } else if (el.isContentEditable) {
        entry.contentEditable = true;
        entry.value = String(el.innerText || el.textContent || '').trim().slice(0, 240);
      } else {
        entry.value = String(el.value || '').slice(0, 240);
      }
      fields.push(entry);
    }
    try {
      for (const btn of rootNode.querySelectorAll(SUBMIT_SEL)) {
        if (submits.length >= 20) break;
        const r = btn.getBoundingClientRect();
        if (!r.width || !r.height) continue;
        submits.push({
          ref: refFor(btn),
          tag: btn.tagName.toLowerCase(),
          type: btn.getAttribute('type') || '',
          text: String(btn.innerText || (btn.tagName === 'INPUT' && String(btn.type || '').toLowerCase() === 'submit' ? btn.value : '') || btn.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim().slice(0, 120),
          disabled: !!btn.disabled,
          shadow: inShadow,
        });
      }
    } catch (_) {}
    try {
      for (const fr of rootNode.querySelectorAll('iframe')) {
        if (iframes.length >= 25) break;
        const r = fr.getBoundingClientRect();
        iframes.push({
          src: String(fr.getAttribute('src') || fr.src || '').slice(0, 400),
          name: fr.getAttribute('name') || '',
          title: fr.getAttribute('title') || '',
          visible: r.width > 0 && r.height > 0,
        });
      }
    } catch (_) {}
    try {
      for (const host of rootNode.querySelectorAll('*')) {
        if (host.shadowRoot && shadows < 256) {
          shadows += 1;
          walk(host.shadowRoot, true);
        }
      }
    } catch (_) {}
  };
  walk(rootStart, false);
  return {
    url: location.href,
    title: document.title || '',
    fieldCount: fields.length,
    fields,
    submitButtons: submits,
    iframes,
    shadowRootCount: shadows,
  };
}

async function cmdFormInspect(params) {
  const tabId = Number(params.tabId);
  if (!tabId) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  const tab = await chrome.tabs.get(tabId);
  if (tab.url && isProtectedUrl(tab.url)) {
    throw _tofuError(`Cannot inspect protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  }
  await _assertExpectedDomain(params, tab);
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    func: _inspectFormInPage,
    args: [params.selector || null],
  });
  const value = results && results[0] && results[0].result;
  if (!value) throw _tofuError('Form inspection returned no result', 'runtime', { code: 'form_inspect_empty' });
  return { value, page: await cmdPageState(params) };
}

async function cmdPageBatch(params) {
  const tabId = Number(params.tabId);
  if (!tabId) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  const tab = await chrome.tabs.get(tabId);
  if (tab.url && isProtectedUrl(tab.url)) {
    throw _tofuError(`Cannot interact with protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  }
  if (_isOwnServerTab(tab)) {
    throw _tofuError('Cannot run page_batch on the Tofu client tab', 'precheck', { code: 'own_server_tab_protected' });
  }
  await _assertExpectedDomain(params, tab);
  const steps = Array.isArray(params.steps) ? params.steps : [];
  if (!steps.length || steps.length > 40) {
    throw _tofuError('page_batch requires 1..40 steps', 'precheck', { code: 'invalid_batch_steps' });
  }
  const stopOnError = params.stopOnError !== false;
  const baseTarget = {
    tabId,
    ...(params.frameId != null ? { frameId: params.frameId } : {}),
    ...(params.expectedDocumentId ? { expectedDocumentId: params.expectedDocumentId } : {}),
    ...(params.expectedDomain ? { expectedDomain: params.expectedDomain } : {}),
  };
  const stepResults = [];
  let completed = 0;
  let failedStep = null;

  for (let idx = 0; idx < steps.length; idx += 1) {
    const step = steps[idx] || {};
    const op = String(step.action || step.op || '').trim().toLowerCase();
    // Enforce baseTarget LAST so no step can override tabId/frameId/expectedDocumentId/expectedDomain.
    const merged = mergePageBatchStepParams(baseTarget, step);
    try {
      await _assertExpectedDomain(merged);
      let out;
      if (op === 'fill' || op === 'type') out = await cmdPageFill(merged);
      else if (op === 'select') out = await cmdPageSelect(merged);
      else if (op === 'check') out = await cmdPageCheck(merged);
      else if (op === 'click') out = await cmdPageClick(merged);
      else if (op === 'hover') out = await cmdHoverElement(merged);
      else if (op === 'press') out = await cmdPagePress(merged);
      else if (op === 'scroll') out = await cmdScrollPage(merged);
      else if (op === 'wait') out = await cmdWaitForElement(merged);
      else if (op === 'upload') out = await cmdPageUpload(merged);
      else {
        throw _tofuError(`Unsupported batch step action: ${op}`, 'precheck', { code: 'invalid_batch_action' });
      }
      const val = out && out.value !== undefined ? out.value : out;
      const stepFailed = !!(val && (val.error || val.clicked === false || val.success === false || val.applied === false || val.selected === false || val.found === false));
      stepResults.push({ index: idx, action: op, ok: !stepFailed, result: val });
      if (stepFailed) {
        failedStep = { index: idx, action: op, error: (val && val.error) || 'step returned failure' };
        if (stopOnError) break;
      } else {
        completed += 1;
      }
    } catch (err) {
      const msg = (err && err.message) || String(err);
      stepResults.push({ index: idx, action: op, ok: false, error: msg });
      failedStep = { index: idx, action: op, error: msg };
      if (stopOnError) break;
    }
  }

  const response = {
    ok: failedStep === null,
    total: steps.length,
    completed,
    failedStep,
    results: stepResults,
  };
  if (params.snapshotAfter === true) {
    try {
      const snap = await cmdPageSnapshot(Object.assign({}, baseTarget, {
        format: 'compact',
        scope: params.snapshotScope || 'viewport',
        includeValues: params.includeValues === true,
      }));
      response.snapshot = snap.value;
    } catch (_) {}
  }
  if (params.inspectFormAfter === true) {
    try {
      const form = await cmdFormInspect(baseTarget);
      response.form = form.value;
    } catch (_) {}
  }
  return { value: response, page: await cmdPageState(baseTarget).catch(() => null) };
}

async function cmdPageDialog(params) {
  const tabId = Number(params.tabId);
  if (!tabId) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  const tab = await chrome.tabs.get(tabId);
  if (tab.url && isProtectedUrl(tab.url)) {
    throw _tofuError(`Cannot interact with protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  }
  await _assertExpectedDomain(params, tab);
  const accept = params.accept !== false;
  const promptText = params.promptText != null ? String(params.promptText) : undefined;
  const lease = await _acquireCdp(tabId, 'page_dialog');
  try {
    await _runWithCdpLease(lease, async (target) => {
      await _enableCdpDomain(lease, 'Page').catch(() => {});
      const args = { accept };
      if (promptText !== undefined) args.promptText = promptText;
      await chrome.debugger.sendCommand(target, 'Page.handleJavaScriptDialog', args);
    });
  } finally {
    await _releaseCdp(lease).catch(() => {});
  }
  return { value: { handled: true, accept }, page: await cmdPageState(params).catch(() => null) };
}

// ══════════════════════════════════════════
//  Download URL Resolution, Authenticated Download, and Site Capabilities
// ══════════════════════════════════════════

function _resolveDownloadUrlInPage(ref, selector, textQuery) {
  const norm = (s) => String(s || '').replace(/\s+/g, ' ').trim();
  const deepQuery = (rawSel, root = document) => {
    if (!rawSel) return null;
    const raw = String(rawSel).trim();
    if (!raw) return null;
    if (raw.includes('>>>')) {
      const parts = raw.split('>>>').map(s => s.trim()).filter(Boolean);
      let cur = root;
      for (let i = 0; i < parts.length; i++) {
        if (!cur) return null;
        const hit = deepQuery(parts[i], cur);
        if (!hit) return null;
        cur = (i < parts.length - 1 && hit.shadowRoot) ? hit.shadowRoot : hit;
      }
      return cur;
    }
    try {
      const direct = root.querySelector(raw);
      if (direct) return direct;
    } catch (_) { return null; }
    const q = [root];
    const visited = new Set([root]);
    let shadows = 0;
    while (q.length && shadows < 256) {
      const sc = q.shift();
      for (const n of (sc.querySelectorAll ? sc.querySelectorAll('*') : [])) {
        if (n.shadowRoot && !visited.has(n.shadowRoot)) {
          visited.add(n.shadowRoot);
          shadows += 1;
          try { const hit = n.shadowRoot.querySelector(raw); if (hit) return hit; } catch (_) {}
          q.push(n.shadowRoot);
        }
      }
    }
    return null;
  };
  const deepQueryAll = (rawSel, root = document) => {
    const out = [];
    const seen = new Set();
    const q = [root];
    const visited = new Set([root]);
    let shadows = 0;
    while (q.length && shadows < 256) {
      const sc = q.shift();
      try {
        for (const el of sc.querySelectorAll(rawSel)) {
          if (!seen.has(el)) { seen.add(el); out.push(el); }
        }
      } catch (_) {}
      try {
        for (const n of sc.querySelectorAll('*')) {
          if (n.shadowRoot && !visited.has(n.shadowRoot)) {
            visited.add(n.shadowRoot);
            shadows += 1;
            q.push(n.shadowRoot);
          }
        }
      } catch (_) {}
    }
    return out;
  };
  const extractUrl = (el) => {
    if (!el) return '';
    const direct = el.getAttribute && (
      el.getAttribute('href') ||
      el.getAttribute('data-download-url') ||
      el.getAttribute('data-url') ||
      el.getAttribute('data-href')
    );
    if (direct) return direct;
    if (el.href && typeof el.href === 'string') return el.href;
    const ancestorLink = el.closest && el.closest('a[href]');
    if (ancestorLink && ancestorLink.getAttribute('href')) return ancestorLink.getAttribute('href');
    const childLink = el.querySelector && el.querySelector('a[href]');
    if (childLink && childLink.getAttribute('href')) return childLink.getAttribute('href');
    const form = el.closest && el.closest('form[action]');
    if (form && form.getAttribute('action')) return form.getAttribute('action');
    return '';
  };

  let el = null;
  if (ref) {
    const reg = document[Symbol.for('tofu.pageRefRegistry')];
    const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
    const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
    if (resolved && resolved.isConnected !== false) el = resolved;
  }
  if (!el && selector) {
    el = deepQuery(selector);
  }
  if (!el && textQuery) {
    const needle = norm(textQuery).toLowerCase();
    const candidates = deepQueryAll(
      'a[href],button,[role="link"],[role="button"],[data-download-url],[data-url],[data-href]'
    );
    let partial = null;
    for (const node of candidates) {
      const label = norm(
        (node.getAttribute('aria-label') || '') + ' ' +
        (node.getAttribute('title') || '') + ' ' +
        (node.innerText || node.textContent || '')
      ).toLowerCase();
      if (!label) continue;
      if (label === needle) { el = node; break; }
      if (!partial && label.includes(needle)) partial = node;
    }
    if (!el) el = partial;
  }
  if (!el) {
    return { error: 'No matching download element found on the page.' };
  }
  const raw = extractUrl(el);
  if (!raw) {
    return { error: 'Matched element has no recoverable download URL.' };
  }
  let resolvedUrl;
  try {
    resolvedUrl = new URL(raw, location.href).href;
  } catch (_) {
    return { error: `Invalid download URL: ${raw}` };
  }
  if (!/^https?:\/\//i.test(resolvedUrl)) {
    return { error: `Non-HTTP(S) download URL is not supported: ${resolvedUrl}` };
  }
  return {
    url: resolvedUrl,
    tag: el.tagName ? el.tagName.toLowerCase() : '',
    text: norm(el.innerText || el.getAttribute('aria-label') || '').slice(0, 160),
    filename: (el.getAttribute && el.getAttribute('download')) || '',
  };
}

async function cmdResolveDownloadUrl(params) {
  const tabId = Number(params.tabId);
  if (!tabId) throw _tofuError('No tabId specified', 'precheck', { code: 'missing_tab_id' });
  if (!params.ref && !params.selector && !params.text) {
    throw _tofuError('selector, ref, or text is required to resolve a download URL', 'precheck', { code: 'missing_target' });
  }
  const tab = await chrome.tabs.get(tabId);
  if (tab.url && isProtectedUrl(tab.url)) {
    throw _tofuError(`Cannot read protected page: ${tab.url}`, 'precheck', { code: 'protected_url' });
  }
  await _assertExpectedDomain(params, tab);
  const results = await chrome.scripting.executeScript({
    target: _pageTarget(params),
    func: _resolveDownloadUrlInPage,
    args: [params.ref || null, params.selector || null, params.text || null],
  });
  const res = results && results[0] && results[0].result;
  if (!res || res.error) {
    throw _tofuError((res && res.error) || 'Failed to resolve download URL', 'precheck', { code: 'download_url_not_found' });
  }
  return res;
}

// 2 MiB binary ceiling keeps base64 (~2.67 MiB) comfortably inside the bridge's
// 4 MiB MAX_POLL_BODY_BYTES protocol limit (use fetch_file_to_server for larger files).
const MAX_DOWNLOAD_URL_BYTES = 2 * 1024 * 1024;

function _bytesToBase64(bytes) {
  const chunkSize = 8192;
  let binary = '';
  for (let i = 0; i < bytes.length; i += chunkSize) {
    const slice = bytes.subarray(i, Math.min(i + chunkSize, bytes.length));
    binary += String.fromCharCode.apply(null, slice);
  }
  return btoa(binary);
}

async function cmdDownloadUrl(params) {
  const rawUrl = String(params.url || '').trim();
  if (!/^https?:\/\//i.test(rawUrl)) {
    throw _tofuError('download_url requires an http:// or https:// URL', 'precheck', { code: 'invalid_url' });
  }
  if (isProtectedUrl(rawUrl)) {
    throw _tofuError(`Cannot download protected URL: ${_urlForDiagnostic(rawUrl)}`, 'precheck', { code: 'protected_url' });
  }
  if (_isOwnServerTab({ url: rawUrl })) {
    throw _tofuError('Cannot download from the Tofu server origin', 'precheck', { code: 'own_server_tab_protected' });
  }
  const expectedDomain = typeof params.expectedDomain === 'string' ? params.expectedDomain.trim() : '';
  if (expectedDomain && !hostnameMatchesExpectedDomain(rawUrl, expectedDomain)) {
    throw _tofuError(
      `Download URL host does not match expectedDomain (${normalizeDomainHost(expectedDomain)})`,
      'precheck',
      { code: 'domain_mismatch' },
    );
  }
  const initialOrigin = (() => { try { return new URL(rawUrl).origin; } catch (_) { return ''; } })();
  const resp = await fetch(rawUrl, { credentials: 'include', redirect: 'follow' });
  const finalUrl = resp.url || rawUrl;
  const cancelBody = async () => {
    if (resp.body && typeof resp.body.cancel === 'function') await resp.body.cancel().catch(() => {});
  };
  if (isProtectedUrl(finalUrl) || !/^https?:\/\//i.test(finalUrl)) {
    await cancelBody();
    throw _tofuError(`Download redirected to protected URL: ${_urlForDiagnostic(finalUrl)}`, 'precheck', { code: 'protected_url' });
  }
  if (_isOwnServerTab({ url: finalUrl })) {
    await cancelBody();
    throw _tofuError('Download redirected to the Tofu server origin', 'precheck', { code: 'own_server_tab_protected' });
  }
  if (expectedDomain && !hostnameMatchesExpectedDomain(finalUrl, expectedDomain)) {
    await cancelBody();
    throw _tofuError(
      `Download redirected outside expectedDomain (${normalizeDomainHost(expectedDomain)}): ${_urlForDiagnostic(finalUrl)}`,
      'precheck',
      { code: 'redirect_domain_mismatch' },
    );
  }
  const finalOrigin = (() => { try { return new URL(finalUrl).origin; } catch (_) { return ''; } })();
  const sameScopeRedirect = (initialOrigin && finalOrigin === initialOrigin)
    || (expectedDomain && hostnameMatchesExpectedDomain(finalUrl, expectedDomain));
  if (!sameScopeRedirect && params.allowCrossOriginRedirect !== true) {
    await cancelBody();
    throw _tofuError(
      `Download redirected across origins (${_urlForDiagnostic(rawUrl)} -> ${_urlForDiagnostic(finalUrl)}); pass allowCrossOriginRedirect or expectedDomain to authorize`,
      'precheck',
      { code: 'cross_origin_redirect_blocked' },
    );
  }
  if (!resp.ok) {
    await cancelBody();
    throw _tofuError(`Download failed with HTTP ${resp.status} for ${_urlForDiagnostic(finalUrl)}`, 'runtime', { code: `http_${resp.status}` });
  }
  let bytes;
  if (resp.body && typeof resp.body.getReader === 'function') {
    const reader = resp.body.getReader();
    const chunks = [];
    let total = 0;
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!value) continue;
      total += value.byteLength;
      if (total > MAX_DOWNLOAD_URL_BYTES) {
        await reader.cancel().catch(() => {});
        throw _tofuError(
          `Downloaded payload exceeds the ${MAX_DOWNLOAD_URL_BYTES / (1024 * 1024)} MiB bridge receipt limit`,
          'runtime',
          { code: 'payload_too_large' },
        );
      }
      chunks.push(value);
    }
    bytes = new Uint8Array(total);
    let offset = 0;
    for (const chunk of chunks) {
      bytes.set(chunk, offset);
      offset += chunk.byteLength;
    }
  } else {
    const buf = new Uint8Array(await resp.arrayBuffer());
    if (buf.byteLength > MAX_DOWNLOAD_URL_BYTES) {
      throw _tofuError(
        `Downloaded payload exceeds the ${MAX_DOWNLOAD_URL_BYTES / (1024 * 1024)} MiB bridge receipt limit`,
        'runtime',
        { code: 'payload_too_large' },
      );
    }
    bytes = buf;
  }
  return {
    dataBase64: _bytesToBase64(bytes),
    bytes: bytes.byteLength,
    contentType: (resp.headers && resp.headers.get && resp.headers.get('content-type')) || 'application/octet-stream',
    finalUrl,
    status: resp.status,
  };
}

const SITE_CAPABILITY_DOMAINS = Object.freeze({
  github: ['github.com', 'api.github.com'],
  arxiv: ['arxiv.org', 'export.arxiv.org'],
  openreview: ['openreview.net', 'api2.openreview.net', 'api.openreview.net'],
  linear: ['linear.app'],
  notion: ['notion.so', 'www.notion.so'],
  jira: ['atlassian.net'],
});

function _hostMatchesSiteDomains(hostname, domains) {
  const host = String(hostname || '').toLowerCase().replace(/\.$/, '');
  return domains.some((d) => host === d || host.endsWith('.' + d));
}

function _resolveSiteCapabilityTarget(site, operation, siteParams) {
  const domains = SITE_CAPABILITY_DOMAINS[site];
  if (!domains) {
    throw _tofuError(`Unsupported site capability: ${site}`, 'precheck', { code: 'unsupported_site' });
  }
  const p = (siteParams && typeof siteParams === 'object') ? siteParams : {};
  const explicitUrl = typeof p.url === 'string' ? p.url.trim() : '';
  if (explicitUrl) {
    let parsed;
    try { parsed = new URL(explicitUrl); } catch (_) {
      throw _tofuError(`Invalid site URL: ${explicitUrl}`, 'precheck', { code: 'invalid_url' });
    }
    if (!/^https?:$/i.test(parsed.protocol) || !_hostMatchesSiteDomains(parsed.hostname, domains)) {
      throw _tofuError(`URL host '${parsed.hostname}' is outside allowed domains for site '${site}'`, 'precheck', { code: 'domain_mismatch' });
    }
    return { url: parsed.href, preferJson: parsed.hostname.startsWith('api.') || parsed.hostname.startsWith('api2.') };
  }

  const enc = (v) => encodeURIComponent(String(v || '').trim());
  const owner = String(p.owner || p.org || '').trim();
  const repo = String(p.repo || '').trim();
  const num = p.number != null ? String(p.number).trim() : '';
  const query = String(p.query || p.q || '').trim();

  if (site === 'github') {
    if (operation === 'read_issue' && owner && repo && num) {
      return { url: `https://api.github.com/repos/${enc(owner)}/${enc(repo)}/issues/${enc(num)}`, fallbackUrl: `https://github.com/${enc(owner)}/${enc(repo)}/issues/${enc(num)}`, preferJson: true };
    }
    if (operation === 'read_pr' && owner && repo && num) {
      return { url: `https://api.github.com/repos/${enc(owner)}/${enc(repo)}/pulls/${enc(num)}`, fallbackUrl: `https://github.com/${enc(owner)}/${enc(repo)}/pull/${enc(num)}`, preferJson: true };
    }
    if (operation === 'list_notifications') {
      return { url: 'https://github.com/notifications', preferJson: false };
    }
    if (operation === 'search_code' && query) {
      return { url: `https://github.com/search?q=${enc(query)}&type=code`, preferJson: false };
    }
    throw _tofuError(`github.${operation} requires 'url' or structured parameters (e.g., owner/repo/number or query).`, 'precheck', { code: 'missing_site_params' });
  }
  if (site === 'arxiv') {
    const id = String(p.id || p.paperId || p.arxivId || '').trim();
    if (operation === 'read_abs' && id) {
      return { url: `https://arxiv.org/abs/${enc(id)}`, preferJson: false };
    }
    if (operation === 'list_recent') {
      const cat = String(p.category || 'cs.AI').trim();
      return { url: `https://arxiv.org/list/${enc(cat)}/recent`, preferJson: false };
    }
    throw _tofuError(`arxiv.${operation} requires 'url' or 'id'/'category'.`, 'precheck', { code: 'missing_site_params' });
  }
  if (site === 'openreview') {
    const forum = String(p.forum || p.forumId || p.forum_id || p.id || '').trim();
    const limit = Math.max(1, Math.min(100, Number(p.limit) || 25));
    const offset = Math.max(0, Number(p.offset) || 0);
    if ((operation === 'read_forum' || operation === 'list_reviews') && forum) {
      return {
        url: `https://api2.openreview.net/notes?forum=${enc(forum)}&limit=100`,
        v1Url: `https://api.openreview.net/notes?forum=${enc(forum)}&limit=100`,
        fallbackUrl: `https://openreview.net/forum?id=${enc(forum)}`,
        preferJson: true,
        openreviewMode: operation,
        forum,
      };
    }
    if (operation === 'search_notes' && query) {
      return {
        url: `https://api2.openreview.net/notes/search?query=${enc(query)}&limit=${limit}&offset=${offset}`,
        fallbackUrl: `https://openreview.net/search?term=${enc(query)}`,
        preferJson: true,
        openreviewMode: 'search_notes',
      };
    }
    if (operation === 'list_venue_submissions') {
      const venue = String(p.venue || p.venueid || p.invitation || '').trim();
      if (!venue) {
        throw _tofuError(`openreview.list_venue_submissions requires 'venue' (e.g. 'ICLR.cc/2026/Conference').`, 'precheck', { code: 'missing_site_params' });
      }
      return {
        url: `https://api2.openreview.net/notes?content.venueid=${enc(venue)}&limit=${limit}&offset=${offset}`,
        fallbackUrl: `https://openreview.net/group?id=${enc(venue)}`,
        preferJson: true,
        openreviewMode: 'list_venue_submissions',
      };
    }
    if (operation === 'my_tasks') {
      return {
        url: 'https://openreview.net/tasks',
        preferJson: false,
      };
    }
    throw _tofuError(`openreview.${operation} requires 'url' or structured parameters ('forum'/'id', 'query', or 'venue').`, 'precheck', { code: 'missing_site_params' });
  }
  if (site === 'linear') {
    const workspace = String(p.workspace || '').trim();
    const issueId = String(p.issueId || p.identifier || p.id || '').trim();
    if (operation === 'read_issue' && workspace && issueId) {
      return { url: `https://linear.app/${enc(workspace)}/issue/${enc(issueId)}`, preferJson: false };
    }
    if (operation === 'list_issues' && workspace) {
      return { url: `https://linear.app/${enc(workspace)}/issues`, preferJson: false };
    }
    throw _tofuError(`linear.${operation} requires 'url' or 'workspace' (+ 'issueId').`, 'precheck', { code: 'missing_site_params' });
  }
  if (site === 'notion') {
    if (operation === 'search_pages' && query) {
      return { url: `https://www.notion.so/search?q=${enc(query)}`, preferJson: false };
    }
    throw _tofuError(`notion.${operation} requires 'url'${operation === 'search_pages' ? " or 'query'" : ''}.`, 'precheck', { code: 'missing_site_params' });
  }
  if (site === 'jira') {
    const tenant = String(p.tenant || p.domain || '').trim();
    const issueKey = String(p.issueKey || p.key || '').trim();
    if (tenant && /^[a-z0-9-]+$/i.test(tenant)) {
      if (operation === 'read_issue' && issueKey) {
        return { url: `https://${tenant}.atlassian.net/browse/${enc(issueKey)}`, preferJson: false };
      }
      if (operation === 'search_issues' && query) {
        return { url: `https://${tenant}.atlassian.net/issues/?jql=${enc(query)}`, preferJson: false };
      }
    }
    throw _tofuError(`jira.${operation} requires 'url' or 'tenant' + ('issueKey' or 'query').`, 'precheck', { code: 'missing_site_params' });
  }
  throw _tofuError(`Unsupported site operation: ${site}.${operation}`, 'precheck', { code: 'unsupported_operation' });
}

async function cmdSiteCapability(params, temporaryTabs = _createTemporaryTabScope(), connection = bridgeConnection()) {
  const site = String(params.site || '').trim().toLowerCase();
  const operation = String(params.operation || '').trim();
  if (!site || !operation) {
    throw _tofuError('site_capability requires both site and operation', 'precheck', { code: 'missing_site_or_operation' });
  }
  const target = _resolveSiteCapabilityTarget(site, operation, params.params || {});
  const domains = SITE_CAPABILITY_DOMAINS[site];

  if (target.preferJson) {
    const urlsToTry = [target.url];
    if (target.v1Url) urlsToTry.push(target.v1Url);
    for (const candidateUrl of urlsToTry) {
      try {
        const resp = await fetch(candidateUrl, {
          credentials: 'include',
          redirect: 'follow',
          headers: { Accept: 'application/json' },
        });
        const finalHost = (() => { try { return new URL(resp.url || candidateUrl).hostname; } catch (_) { return ''; } })();
        if (resp.ok && _hostMatchesSiteDomains(finalHost, domains)) {
          const ct = String((resp.headers && resp.headers.get && resp.headers.get('content-type')) || '');
          if (/json/i.test(ct)) {
            const rawData = await resp.json();
            // If APIv2 returned empty notes for an older APIv1 venue, try v1Url next.
            if (target.v1Url && candidateUrl === target.url && Array.isArray(rawData && rawData.notes) && rawData.notes.length === 0) {
              continue;
            }
            let data = rawData;
            if (site === 'openreview' && Array.isArray(rawData && rawData.notes) &&
                (target.openreviewMode === 'read_forum' || target.openreviewMode === 'list_reviews')) {
              const valOf = (v) => (v && typeof v === 'object' && Object.prototype.hasOwnProperty.call(v, 'value')) ? v.value : v;
              const unwrap = (content) => {
                const out = {};
                if (!content || typeof content !== 'object') return out;
                for (const [k, v] of Object.entries(content)) out[k] = valOf(v);
                return out;
              };
              const notes = rawData.notes;
              const paperNote = notes.find(n => n.id === (target.forum || n.forum) || n.id === n.forum) || notes[0] || null;
              const reviews = [];
              const metaReviews = [];
              const rebuttals = [];
              const comments = [];
              for (const n of notes) {
                if (paperNote && n.id === paperNote.id) continue;
                const inv = (Array.isArray(n.invitations) ? n.invitations.join(' ') : String(n.invitation || '')).toLowerCase();
                const row = { id: n.id, replyto: n.replyto, signatures: n.signatures || [], cdate: n.cdate, mdate: n.mdate, content: unwrap(n.content) };
                if (inv.includes('meta_review') || inv.includes('decision')) metaReviews.push(row);
                else if (inv.includes('official_review') || inv.includes('/review')) reviews.push(row);
                else if (inv.includes('rebuttal') || inv.includes('response')) rebuttals.push(row);
                else comments.push(row);
              }
              const paperContent = paperNote ? unwrap(paperNote.content) : {};
              const pdfPath = paperContent.pdf ? (String(paperContent.pdf).startsWith('http') ? paperContent.pdf : `https://openreview.net${paperContent.pdf}`) : (target.forum ? `https://openreview.net/pdf?id=${encodeURIComponent(target.forum)}` : '');
              const apiVersion = candidateUrl.includes('api2.openreview.net') ? 'v2' : 'v1';
              data = target.openreviewMode === 'list_reviews'
                ? { forum: target.forum, api_version: apiVersion, title: paperContent.title || '', pdf_url: pdfPath, review_count: reviews.length, reviews, meta_reviews: metaReviews }
                : { forum: target.forum, api_version: apiVersion, pdf_url: pdfPath, paper: paperNote ? { id: paperNote.id, title: paperContent.title || '', signatures: paperNote.signatures || [], content: paperContent, pdf_url: pdfPath } : null, total_notes: notes.length, reviews, meta_reviews: metaReviews, rebuttals, comments };
            }
            return {
              ok: true,
              site,
              operation,
              transport: 'json_api',
              url: resp.url || candidateUrl,
              data,
              observation: { site, operation, url: resp.url || candidateUrl, transport: 'json_api', ok: true },
            };
          }
        }
      } catch (_) {
        // Fall through to v1 or rendered browser fetch.
      }
    }
  }

  const pageUrl = target.fallbackUrl || target.url;
  const fetched = await cmdFetchUrl({ url: pageUrl, maxChars: 40000 }, temporaryTabs, connection);
  return {
    ok: true,
    site,
    operation,
    transport: 'browser_fetch',
    url: fetched.url || pageUrl,
    title: fetched.title || '',
    text: fetched.text || '',
    status: fetched.httpStatus || null,
    observation: {
      site,
      operation,
      url: fetched.url || pageUrl,
      transport: 'browser_fetch',
      ok: true,
    },
  };
}

// ══════════════════════════════════════════
//  DevTools Bridge (Console / Runtime / Debugger)
// ══════════════════════════════════════════

function _devtoolsText(value, limit = 4000) {
  const raw = String(value == null ? '' : value);
  const redacted = redactSensitiveText(raw);
  return redacted.length > limit ? redacted.slice(0, limit) + '…' : redacted;
}

function _remoteObjectPreview(remote) {
  const value = remote || {};
  if (Object.prototype.hasOwnProperty.call(value, 'value')) {
    return typeof value.value === 'string'
      ? _devtoolsText(value.value) : value.value;
  }
  if (value.unserializableValue != null) return String(value.unserializableValue);
  if (value.description) return _devtoolsText(value.description, 1000);
  return value.type || 'undefined';
}

function _appendDevtoolsEntry(sink, entry) {
  if (!sink || !entry) return;
  sink.consoleEntries = Array.isArray(sink.consoleEntries) ? sink.consoleEntries : [];
  sink.consoleChars = Number(sink.consoleChars) || 0;
  sink.droppedConsoleEntries = Number(sink.droppedConsoleEntries) || 0;
  let chars = 0;
  try { chars = JSON.stringify(entry).length; } catch (_) { chars = 1000; }
  if (sink.consoleEntries.length >= DEVTOOLS_MAX_LOG_ENTRIES ||
      sink.consoleChars + chars > DEVTOOLS_MAX_LOG_CHARS) {
    sink.droppedConsoleEntries++;
    return;
  }
  sink.consoleEntries.push(entry);
  sink.consoleChars += chars;
  sink.lastActivityAt = Date.now();
}

function _rememberDevtoolsSnapshot(tabId, snapshot) {
  const key = Number(tabId);
  if (!key || !snapshot) return;
  const entries = Array.isArray(snapshot.entries)
    ? snapshot.entries.slice(0, DEVTOOLS_MAX_LOG_ENTRIES) : [];
  _recentDevtoolsByTab.delete(key);
  _recentDevtoolsByTab.set(key, {
    url: String(snapshot.url || ''), entries,
    droppedEntries: Number(snapshot.droppedEntries) || 0,
    capturedAt: Number(snapshot.capturedAt) || Date.now(),
  });
  while (_recentDevtoolsByTab.size > DEVTOOLS_RECENT_TABS) {
    _recentDevtoolsByTab.delete(_recentDevtoolsByTab.keys().next().value);
  }
}

function _devtoolsEventEntry(source, method, params) {
  const sessionId = String((source && source.sessionId) || '');
  if (method === 'Runtime.consoleAPICalled') {
    const stack = params.stackTrace && params.stackTrace.callFrames || [];
    const top = stack[0] || {};
    const argsPreview = (params.args || []).slice(0, 20).map(_remoteObjectPreview);
    return {
      kind: 'console', level: String(params.type || 'log'),
      text: redactSensitiveText(
        (params.args || []).map(_remoteObjectPreview)
          .map((value) => typeof value === 'string' ? value : JSON.stringify(value))
          .join(' '),
      ).slice(0, 12000),
      args: argsPreview,
      timestamp: Number(params.timestamp) || Date.now(),
      url: redactUrlSecrets(String(top.url || '')), line: Number(top.lineNumber) || 0,
      column: Number(top.columnNumber) || 0,
      executionContextId: Number(params.executionContextId) || 0,
      ...(sessionId ? {sessionId} : {}),
    };
  }
  if (method === 'Runtime.exceptionThrown') {
    const detail = params.exceptionDetails || {};
    const stack = detail.stackTrace && detail.stackTrace.callFrames || [];
    const top = stack[0] || {};
    return {
      kind: 'exception', level: 'error',
      text: _devtoolsText(
        (detail.exception && detail.exception.description) || detail.text || 'Exception',
        12000),
      timestamp: Number(params.timestamp) || Date.now(),
      url: redactUrlSecrets(String(detail.url || top.url || '')),
      line: Number(detail.lineNumber != null ? detail.lineNumber : top.lineNumber) || 0,
      column: Number(detail.columnNumber != null ? detail.columnNumber : top.columnNumber) || 0,
      ...(sessionId ? {sessionId} : {}),
    };
  }
  if (method === 'Log.entryAdded') {
    const row = params.entry || {};
    return {
      kind: 'log', level: String(row.level || 'info'),
      source: String(row.source || ''), text: _devtoolsText(row.text, 12000),
      timestamp: Number(params.timestamp) || Date.now(),
      url: redactUrlSecrets(String(row.url || '')), line: Number(row.lineNumber) || 0,
      ...(sessionId ? {sessionId} : {}),
    };
  }
  return null;
}

function _sameOriginUrl(left, right) {
  try { return new URL(String(left)).origin === new URL(String(right)).origin; }
  catch (_) { return false; }
}

function _publicCallFrame(frame) {
  const location = frame.location || {};
  return {
    callFrameId: String(frame.callFrameId || ''),
    functionName: String(frame.functionName || '(anonymous)'),
    url: String(frame.url || ''),
    lineNumber: Number(location.lineNumber) || 0,
    columnNumber: Number(location.columnNumber) || 0,
    scopeChain: (frame.scopeChain || []).slice(0, 12).map((scope) => ({
      type: String(scope.type || ''), name: String(scope.name || ''),
      object: _remoteObjectPreview(scope.object),
    })),
  };
}

async function _attachDebugChild(session, source, params) {
  if (!session || !session.active) return;
  const sessionId = String(params.sessionId || '');
  const info = params.targetInfo || {};
  if (!sessionId) return;
  // A top-page grant must never silently authorize a cross-origin iframe or
  // worker. Same-origin related targets are enough for framework workers and
  // OOPIFs while preserving the server's exact-domain authority boundary.
  if (!_sameOriginUrl(session.url, info.url || session.url) ||
      session.targets.size >= DEVTOOLS_MAX_CONTEXTS) {
    try {
      await chrome.debugger.sendCommand(source, 'Target.detachFromTarget', {sessionId});
    } catch (_) {}
    return;
  }
  session.targets.set(sessionId, {
    sessionId, targetId: String(info.targetId || ''),
    type: String(info.type || ''), title: String(info.title || ''),
    url: String(info.url || ''),
  });
  const child = {tabId: session.tabId, sessionId};
  try {
    await chrome.debugger.sendCommand(child, 'Runtime.enable');
    await chrome.debugger.sendCommand(child, 'Log.enable');
    await chrome.debugger.sendCommand(child, 'Debugger.enable', {
      maxScriptsCacheSize: 2 * 1024 * 1024,
    });
    await chrome.debugger.sendCommand(child, 'Target.setAutoAttach', {
      autoAttach: true, waitForDebuggerOnStart: false, flatten: true,
      filter: [{type: 'iframe', exclude: false}, {type: 'worker', exclude: false}],
    });
  } catch (error) {
    session.targets.delete(sessionId);
    console.warn('[DevTools] related target attach failed:', error && error.message);
  }
}

function _debugSessionForSource(source) {
  const session = _debugSessions.get(Number(source && source.tabId));
  return session && session.active ? session : null;
}

function _onDevtoolsDebuggerEvent(source, method, params) {
  const tabId = Number(source && source.tabId);
  const relatedSessionId = String((source && source.sessionId) || '');
  const session = _debugSessionForSource(source);
  const relatedSourceAllowed = !relatedSessionId || !!(
    session && session.targets.has(relatedSessionId));
  const entry = _devtoolsEventEntry(source, method, params || {});
  if (entry) {
    const sinks = new Set();
    const capture = _networkCaptureForTab(tabId);
    if (relatedSourceAllowed && capture && capture.cdpAttached && !capture.stopping) {
      sinks.add(capture);
    }
    if (session && relatedSourceAllowed) sinks.add(session);
    for (const observer of _devtoolsObservers.values()) {
      if (relatedSourceAllowed && observer.tabId === tabId) sinks.add(observer);
    }
    for (const sink of sinks) _appendDevtoolsEntry(sink, entry);
  }

  if (!session) {
    if (method === 'Runtime.executionContextCreated') {
      for (const observer of _devtoolsObservers.values()) {
        if (observer.tabId !== tabId || observer.contexts.length >= DEVTOOLS_MAX_CONTEXTS) continue;
        const context = params.context || {};
        observer.contexts.push({
          id: Number(context.id) || 0, name: String(context.name || ''),
          origin: String(context.origin || ''),
          frameId: String((context.auxData && context.auxData.frameId) || ''),
          isDefault: !!(context.auxData && context.auxData.isDefault),
        });
      }
    }
    return;
  }

  if (method === 'Target.attachedToTarget') {
    _attachDebugChild(session, source, params || {}).catch(() => {});
    return;
  }
  if (method === 'Target.detachedFromTarget') {
    session.targets.delete(String(params.sessionId || ''));
    return;
  }
  // A related session is inserted into ``targets`` only after its target URL
  // passes the same-origin gate. Ignore any event Chrome races ahead of the
  // detach for a rejected cross-origin iframe/worker.
  if (!relatedSourceAllowed) return;
  if (method === 'Runtime.executionContextCreated') {
    const context = params.context || {};
    const key = `${String((source && source.sessionId) || 'root')}:${Number(context.id) || 0}`;
    if (session.contexts.size >= DEVTOOLS_MAX_CONTEXTS && !session.contexts.has(key)) {
      session.contexts.delete(session.contexts.keys().next().value);
    }
    session.contexts.set(key, {
      id: Number(context.id) || 0, name: String(context.name || ''),
      origin: String(context.origin || ''),
      frameId: String((context.auxData && context.auxData.frameId) || ''),
      isDefault: !!(context.auxData && context.auxData.isDefault),
      sessionId: String((source && source.sessionId) || ''),
    });
    return;
  }
  if (method === 'Runtime.executionContextDestroyed') {
    const id = Number(params.executionContextId) || 0;
    for (const [key, context] of session.contexts) {
      if (context.id === id && context.sessionId === String((source && source.sessionId) || '')) {
        session.contexts.delete(key);
      }
    }
    return;
  }
  if (method === 'Debugger.scriptParsed') {
    const scriptId = String(params.scriptId || '');
    if (!scriptId) return;
    const scriptSessionId = String((source && source.sessionId) || '');
    const scriptKey = `${scriptSessionId || 'root'}:${scriptId}`;
    if (session.scripts.size >= DEVTOOLS_MAX_SCRIPTS && !session.scripts.has(scriptKey)) {
      session.scripts.delete(session.scripts.keys().next().value);
    }
    session.scripts.set(scriptKey, {
      scriptId, url: String(params.url || ''),
      startLine: Number(params.startLine) || 0,
      startColumn: Number(params.startColumn) || 0,
      endLine: Number(params.endLine) || 0,
      endColumn: Number(params.endColumn) || 0,
      length: Number(params.length) || 0,
      hash: String(params.hash || ''),
      sessionId: scriptSessionId,
    });
    return;
  }
  if (method === 'Debugger.paused') {
    if (session.pauseFailsafe) clearTimeout(session.pauseFailsafe);
    session.paused = {
      reason: String(params.reason || 'other'),
      data: params.data && typeof params.data === 'object' ? params.data : {},
      hitBreakpoints: (params.hitBreakpoints || []),
      callFrames: (params.callFrames || []).slice(0, 20).map(_publicCallFrame),
      sessionId: String((source && source.sessionId) || ''),
      pausedAt: Date.now(),
    };
    session.pauseFailsafe = setTimeout(() => {
      _resumeDebugSession(session, 'resume', true).catch(() => {});
    }, DEVTOOLS_PAUSE_FAILSAFE_MS);
    return;
  }
  if (method === 'Debugger.resumed') {
    if (session.pauseFailsafe) clearTimeout(session.pauseFailsafe);
    session.pauseFailsafe = null;
    session.paused = null;
  }
}

function _debugTarget(session, sessionId = '') {
  return sessionId
    ? {tabId: session.tabId, sessionId: String(sessionId)}
    : session.lease.target;
}

function _debugState(session) {
  if (!session || !session.active) return {active: false};
  return {
    active: true, startedAt: session.startedAt,
    expiresInMs: Math.max(0, session.expiresAt - Date.now()),
    paused: session.paused,
    breakpoints: Array.from(session.breakpoints.values()),
    contexts: Array.from(session.contexts.values()).slice(0, DEVTOOLS_MAX_CONTEXTS),
    targets: Array.from(session.targets.values()).slice(0, DEVTOOLS_MAX_CONTEXTS),
    scripts: Array.from(session.scripts.values()).slice(-DEVTOOLS_MAX_SCRIPTS),
    consoleEntries: session.consoleEntries.slice(-DEVTOOLS_MAX_LOG_ENTRIES),
    droppedConsoleEntries: session.droppedConsoleEntries,
  };
}

async function _startDebugSession(tab, ttlMs) {
  const tabId = Number(tab.id);
  const existing = _debugSessions.get(tabId);
  if (existing && existing.active) return existing.initializing || existing;
  const lease = await _acquireCdp(tabId, 'javascript-debugger');
  // Another start may have acquired/published the same tab while we awaited
  // attachment. Join that owner and return our redundant physical lease.
  const joined = _debugSessions.get(tabId);
  if (joined && joined.active) {
    await _releaseCdp(lease);
    return joined.initializing || joined;
  }
  const session = {
    tabId, url: String(tab.url || ''), lease, active: true,
    startedAt: Date.now(), expiresAt: Date.now() + ttlMs,
    consoleEntries: [], consoleChars: 0, droppedConsoleEntries: 0,
    contexts: new Map(), targets: new Map(), scripts: new Map(),
    breakpoints: new Map(), paused: null, pauseFailsafe: null,
    expiryTimer: null,
  };
  _debugSessions.set(tabId, session);
  session.initializing = (async () => {
    try {
      await _runWithCdpLease(lease, async (target) => {
        await _enableCdpDomain(lease, 'Runtime');
        await _enableCdpDomain(lease, 'Log');
        await _enableCdpDomain(lease, 'Debugger', {
          maxScriptsCacheSize: 2 * 1024 * 1024,
        });
        await chrome.debugger.sendCommand(target, 'Target.setAutoAttach', {
          autoAttach: true, waitForDebuggerOnStart: false, flatten: true,
          filter: [{type: 'iframe', exclude: false}, {type: 'worker', exclude: false}],
        });
      });
      if (!session.active || _debugSessions.get(tabId) !== session) {
        throw new Error('Debugger start was cancelled during setup');
      }
      session.expiryTimer = setTimeout(() => {
        _stopDebugSession(tabId, 'timeout').catch(() => {});
      }, ttlMs);
      return session;
    } catch (error) {
      if (_debugSessions.get(tabId) === session) _debugSessions.delete(tabId);
      session.active = false;
      await _releaseCdp(lease).catch(() => {});
      throw error;
    }
  })();
  return session.initializing;
}

async function _resumeDebugSession(session, action = 'resume', failsafe = false) {
  if (!session || !session.active || !session.paused) {
    return {resumed: false, reason: 'not-paused'};
  }
  const commands = {
    resume: 'Debugger.resume', step_over: 'Debugger.stepOver',
    step_into: 'Debugger.stepInto', step_out: 'Debugger.stepOut',
  };
  const command = commands[action];
  if (!command) throw new Error(`Unsupported debugger continuation: ${action}`);
  const target = _debugTarget(session, session.paused.sessionId);
  await _runWithCdpLease(
    session.lease, () => chrome.debugger.sendCommand(target, command));
  if (session.pauseFailsafe) clearTimeout(session.pauseFailsafe);
  session.pauseFailsafe = null;
  session.paused = null;
  return {resumed: true, action, failsafe: !!failsafe};
}

async function _stopDebugSession(tabId, reason = 'requested') {
  const key = Number(tabId);
  const session = _debugSessions.get(key);
  if (!session) return {stopped: false, reason: 'not-active'};
  _debugSessions.delete(key);
  session.active = false;
  if (session.expiryTimer) clearTimeout(session.expiryTimer);
  if (session.pauseFailsafe) clearTimeout(session.pauseFailsafe);
  await _runWithCdpLease(session.lease, async () => {
    try {
      if (session.paused) {
        await chrome.debugger.sendCommand(
          _debugTarget(session, session.paused.sessionId), 'Debugger.resume');
      }
    } catch (_) {}
    try {
      await chrome.debugger.sendCommand(session.lease.target, 'Target.setAutoAttach', {
        autoAttach: false, waitForDebuggerOnStart: false, flatten: true,
      });
    } catch (_) {}
    try {
      await _disableCdpDomain(session.lease, 'Debugger');
    } catch (_) {}
  }).catch(() => {});
  _rememberDevtoolsSnapshot(key, {
    url: session.url, entries: session.consoleEntries,
    droppedEntries: session.droppedConsoleEntries, capturedAt: Date.now(),
  });
  await _releaseCdp(session.lease).catch(() => {});
  return {stopped: true, reason};
}

function _objectBudgetText(state, value, limit = 4000) {
  const text = _devtoolsText(value, Math.min(limit, Math.max(0, state.maxChars - state.chars)));
  state.chars += text.length;
  if (state.chars >= state.maxChars) state.truncated = true;
  return text;
}

async function _serializeRemoteObject(target, remote, depth, state) {
  state.nodes++;
  if (state.nodes > state.maxNodes || state.chars >= state.maxChars) {
    state.truncated = true;
    return '[truncated]';
  }
  const value = remote || {};
  if (Object.prototype.hasOwnProperty.call(value, 'value')) {
    if (typeof value.value === 'string') return _objectBudgetText(state, value.value);
    return value.value;
  }
  if (value.unserializableValue != null) {
    return _objectBudgetText(state, value.unserializableValue, 200);
  }
  if (!value.objectId) {
    return _objectBudgetText(state, value.description || value.type || 'undefined', 1000);
  }
  if (state.seen.has(value.objectId)) return '[circular]';
  const descriptor = {
    type: String(value.type || 'object'),
    ...(value.subtype ? {subtype: String(value.subtype)} : {}),
    ...(value.className ? {className: String(value.className)} : {}),
    ...(value.description
      ? {description: _objectBudgetText(state, value.description, 1000)} : {}),
  };
  if (depth >= state.maxDepth) return descriptor;
  state.seen.add(value.objectId);
  let response;
  try {
    response = await chrome.debugger.sendCommand(target, 'Runtime.getProperties', {
      objectId: value.objectId, ownProperties: true,
      accessorPropertiesOnly: false, generatePreview: true,
    });
  } catch (error) {
    descriptor.error = _objectBudgetText(
      state, (error && error.message) || error || 'properties unavailable', 500);
    return descriptor;
  }
  const properties = {};
  for (const property of (response.result || []).slice(0, 80)) {
    if (state.nodes >= state.maxNodes || state.chars >= state.maxChars) {
      state.truncated = true;
      break;
    }
    const name = _objectBudgetText(state, property.name, 300);
    if (property.value) {
      properties[name] = await _serializeRemoteObject(
        target, property.value, depth + 1, state);
    } else if (property.get || property.set) {
      // Never invoke getters while inspecting: getter side effects would turn
      // a structural read into hidden page mutation.
      properties[name] = property.get && property.set
        ? '[Getter/Setter]' : property.get ? '[Getter]' : '[Setter]';
    } else {
      properties[name] = '[unavailable]';
    }
  }
  descriptor.properties = properties;
  return descriptor;
}

function _exceptionPayload(details) {
  if (!details) return null;
  const stack = details.stackTrace && details.stackTrace.callFrames || [];
  return {
    text: _devtoolsText(
      (details.exception && details.exception.description) || details.text || 'Evaluation failed',
      12000),
    url: String(details.url || ''),
    lineNumber: Number(details.lineNumber) || 0,
    columnNumber: Number(details.columnNumber) || 0,
    stack: stack.slice(0, 30).map((frame) => ({
      functionName: String(frame.functionName || '(anonymous)'),
      url: String(frame.url || ''), lineNumber: Number(frame.lineNumber) || 0,
      columnNumber: Number(frame.columnNumber) || 0,
    })),
  };
}

async function _evaluateWithTarget(target, expression, params) {
  const objectGroup = `tofu-devtools-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
  try {
    const request = {
      expression: String(expression), objectGroup,
      includeCommandLineAPI: true, silent: false,
      awaitPromise: params.awaitPromise !== false,
      userGesture: true, returnByValue: false, generatePreview: true,
    };
    if (params.contextId != null) request.contextId = Number(params.contextId);
    const response = await chrome.debugger.sendCommand(
      target, 'Runtime.evaluate', request);
    if (response.exceptionDetails) {
      return {ok: false, exception: _exceptionPayload(response.exceptionDetails)};
    }
    const state = {
      maxDepth: Math.max(0, Math.min(6, Number(params.maxDepth) || 3)),
      maxNodes: DEVTOOLS_MAX_OBJECT_NODES,
      maxChars: DEVTOOLS_MAX_OBJECT_CHARS,
      nodes: 0, chars: 0, truncated: false, seen: new Set(),
    };
    const value = await _serializeRemoteObject(target, response.result, 0, state);
    return {
      ok: true, value,
      resultType: String((response.result && response.result.type) || ''),
      resultSubtype: String((response.result && response.result.subtype) || ''),
      nodesInspected: state.nodes, truncated: state.truncated,
    };
  } finally {
    try {
      await chrome.debugger.sendCommand(
        target, 'Runtime.releaseObjectGroup', {objectGroup});
    } catch (_) {}
  }
}

function _debugContextTarget(session, params) {
  const requestedSessionId = String(params.sessionId || '');
  if (requestedSessionId) return _debugTarget(session, requestedSessionId);
  if (params.contextId == null) return session.lease.target;
  const contextId = Number(params.contextId);
  const matches = Array.from(session.contexts.values())
    .filter((context) => context.id === contextId);
  if (matches.length > 1) {
    throw new Error('context_id is ambiguous; pass session_id from context_list');
  }
  return _debugTarget(session, matches[0] && matches[0].sessionId);
}

function _debugScript(session, scriptId, requestedSessionId = '') {
  const matches = Array.from(session.scripts.values()).filter((script) => (
    script.scriptId === scriptId
    && (!requestedSessionId || script.sessionId === requestedSessionId)
  ));
  if (matches.length > 1) {
    throw new Error('script_id is ambiguous; pass its session_id');
  }
  return matches[0] || null;
}

function _debugBreakpoint(session, breakpointId, requestedSessionId = '') {
  const matches = Array.from(session.breakpoints.values()).filter((breakpoint) => (
    breakpoint.breakpointId === breakpointId
    && (!requestedSessionId || breakpoint.sessionId === requestedSessionId)
  ));
  if (matches.length > 1) {
    throw new Error('breakpoint_id is ambiguous; pass its session_id');
  }
  return matches[0] || null;
}

async function _observeDevtools(tabId, observeMs, includeContexts = false) {
  const observerId = crypto.randomUUID();
  const observer = {
    observerId, tabId: Number(tabId), consoleEntries: [], consoleChars: 0,
    droppedConsoleEntries: 0, contexts: [], startedAt: Date.now(),
  };
  const lease = await _acquireCdp(tabId, `console-observer:${observerId}`);
  _devtoolsObservers.set(observerId, observer);
  try {
    await _runWithCdpLease(lease, async () => {
      await _enableCdpDomain(lease, 'Runtime');
      await _enableCdpDomain(lease, 'Log');
    });
    await new Promise((resolve) => setTimeout(
      resolve, Math.max(50, Math.min(5000, Number(observeMs) || 250))));
    return {
      entries: observer.consoleEntries,
      droppedEntries: observer.droppedConsoleEntries,
      contexts: includeContexts ? observer.contexts : undefined,
      observedMs: Date.now() - observer.startedAt,
    };
  } finally {
    _devtoolsObservers.delete(observerId);
    await _releaseCdp(lease).catch(() => {});
  }
}

function _mergeConsoleEntries(recent, observed) {
  const out = [];
  const seen = new Set();
  for (const entry of [...(recent || []), ...(observed || [])]) {
    let key;
    try { key = JSON.stringify(entry); } catch (_) { key = String(entry); }
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(entry);
    if (out.length >= DEVTOOLS_MAX_LOG_ENTRIES) break;
  }
  return out;
}

async function cmdDevtools(params) {
  const tabId = Number(params.tabId);
  if (!Number.isInteger(tabId) || tabId <= 0) throw new Error('No valid tabId specified');
  const tab = await chrome.tabs.get(tabId);
  if (tab.url && isProtectedUrl(tab.url)) {
    throw new Error(`Cannot use DevTools on protected page: ${tab.url}`);
  }
  await _assertExpectedDomain(params, tab);
  const action = String(params.action || 'console_read');
  const result = {action, url: String(tab.url || ''), title: String(tab.title || '')};

  if (action === 'console_clear') {
    _recentDevtoolsByTab.delete(tabId);
    const capture = _networkCaptureForTab(tabId);
    const debug = _debugSessions.get(tabId);
    for (const sink of [capture, debug]) {
      if (!sink) continue;
      sink.consoleEntries = [];
      sink.consoleChars = 0;
      sink.droppedConsoleEntries = 0;
    }
    return {...result, cleared: true};
  }
  if (action === 'console_read' || action === 'context_list') {
    const recent = _recentDevtoolsByTab.get(tabId);
    const observed = await _observeDevtools(
      tabId, params.observeMs, action === 'context_list');
    return {
      ...result,
      entries: action === 'console_read'
        ? _mergeConsoleEntries(recent && recent.entries, observed.entries) : undefined,
      droppedEntries: Number((recent && recent.droppedEntries) || 0)
        + Number(observed.droppedEntries || 0),
      contexts: action === 'context_list' ? observed.contexts : undefined,
      observedMs: observed.observedMs,
    };
  }
  if (action === 'evaluate' || action === 'inspect') {
    const expression = String(params.expression || '');
    if (!expression || expression.length > 50000) {
      throw new Error('expression is required and must not exceed 50,000 characters');
    }
    const active = _debugSessions.get(tabId);
    const evalParams = {...params, maxDepth: action === 'inspect'
      ? Math.max(1, Number(params.maxDepth) || 4)
      : Math.max(0, Number(params.maxDepth) || 2)};
    const evaluation = active && active.active
      ? await _runWithCdpLease(active.lease, () =>
          _evaluateWithTarget(
            _debugContextTarget(active, evalParams), expression, evalParams))
      : await (async () => {
          const lease = await _acquireCdp(tabId, `devtools-${action}`);
          try {
            return await _runWithCdpLease(lease, async (target) => {
              await _enableCdpDomain(lease, 'Runtime');
              return _evaluateWithTarget(target, expression, evalParams);
            });
          } finally {
            await _releaseCdp(lease).catch(() => {});
          }
        })();
    return {...result, ...evaluation};
  }
  if (action === 'debug_start') {
    const ttlMs = Math.max(10000, Math.min(
      DEVTOOLS_DEBUG_TTL_MS, Number(params.sessionTtlMs) || 60000));
    const session = await _startDebugSession(tab, ttlMs);
    // Give Runtime/Debugger a brief turn to report existing contexts/scripts.
    await new Promise((resolve) => setTimeout(resolve, 100));
    return {...result, ..._debugState(session)};
  }
  if (action === 'debug_stop') {
    return {...result, ...(await _stopDebugSession(tabId, 'requested'))};
  }

  const session = _debugSessions.get(tabId);
  if (!session || !session.active) {
    throw new Error('No active debug session; call action=debug_start first');
  }
  if (action === 'debug_state') return {...result, ..._debugState(session)};
  if (['resume', 'step_over', 'step_into', 'step_out'].includes(action)) {
    return {...result, ...(await _resumeDebugSession(session, action)),
            state: _debugState(session)};
  }
  if (action === 'pause') {
    const target = _debugTarget(session, String(params.sessionId || ''));
    await _runWithCdpLease(
      session.lease,
      () => chrome.debugger.sendCommand(target, 'Debugger.pause'));
    await new Promise((resolve) => setTimeout(resolve, 80));
    return {...result, requested: true, state: _debugState(session)};
  }
  if (action === 'breakpoint_set') {
    const sourceUrl = String(params.sourceUrl || '');
    if (!sourceUrl) throw new Error('source_url is required for breakpoint_set');
    let breakpointSessionId = String(params.sessionId || '');
    if (!breakpointSessionId) {
      const scriptSessions = new Set(
        Array.from(session.scripts.values())
          .filter((script) => script.url === sourceUrl)
          .map((script) => script.sessionId));
      if (scriptSessions.size === 1) {
        breakpointSessionId = scriptSessions.values().next().value;
      }
    }
    const breakpointTarget = _debugTarget(session, breakpointSessionId);
    const response = await _runWithCdpLease(session.lease, () =>
      chrome.debugger.sendCommand(
      breakpointTarget, 'Debugger.setBreakpointByUrl', {
        url: sourceUrl,
        lineNumber: Math.max(0, Number(params.lineNumber) || 0),
        columnNumber: Math.max(0, Number(params.columnNumber) || 0),
        condition: String(params.condition || '').slice(0, 10000),
      }));
    const breakpoint = {
      breakpointId: String(response.breakpointId || ''), sourceUrl,
      sessionId: breakpointSessionId,
      lineNumber: Math.max(0, Number(params.lineNumber) || 0),
      columnNumber: Math.max(0, Number(params.columnNumber) || 0),
      locations: (response.locations || []).slice(0, 20),
    };
    session.breakpoints.set(
      `${breakpointSessionId || 'root'}:${breakpoint.breakpointId}`,
      breakpoint);
    return {...result, breakpoint};
  }
  if (action === 'breakpoint_remove') {
    const breakpointId = String(params.breakpointId || '');
    if (!breakpointId) throw new Error('breakpoint_id is required');
    const breakpoint = _debugBreakpoint(
      session, breakpointId, String(params.sessionId || ''));
    if (!breakpoint) throw new Error('Unknown or expired breakpoint_id');
    const breakpointTarget = _debugTarget(session, breakpoint.sessionId);
    await _runWithCdpLease(session.lease, () =>
      chrome.debugger.sendCommand(
        breakpointTarget, 'Debugger.removeBreakpoint', {breakpointId}));
    session.breakpoints.delete(
      `${breakpoint.sessionId || 'root'}:${breakpointId}`);
    return {...result, removed: breakpointId, sessionId: breakpoint.sessionId};
  }
  if (action === 'frame_evaluate') {
    if (!session.paused) throw new Error('The debugger is not paused');
    const expression = String(params.expression || '');
    const callFrameId = String(params.callFrameId || '');
    if (!expression || !callFrameId) {
      throw new Error('expression and call_frame_id are required');
    }
    const target = _debugTarget(session, session.paused.sessionId);
    const response = await _runWithCdpLease(session.lease, () =>
      chrome.debugger.sendCommand(target, 'Debugger.evaluateOnCallFrame', {
        callFrameId, expression, includeCommandLineAPI: true,
        silent: false, returnByValue: true, generatePreview: true,
      }));
    return {
      ...result,
      ok: !response.exceptionDetails,
      value: response.result ? _remoteObjectPreview(response.result) : null,
      exception: _exceptionPayload(response.exceptionDetails),
    };
  }
  if (action === 'script_source') {
    const scriptId = String(params.scriptId || '');
    const script = _debugScript(
      session, scriptId, String(params.sessionId || ''));
    if (!script) throw new Error('Unknown or expired script_id');
    const target = _debugTarget(session, script.sessionId);
    const response = await _runWithCdpLease(session.lease, () =>
      chrome.debugger.sendCommand(
        target, 'Debugger.getScriptSource', {scriptId}));
    const source = String(response.scriptSource || '');
    return {
      ...result, script,
      source: source.slice(0, DEVTOOLS_MAX_OBJECT_CHARS),
      sourceLength: source.length,
      truncated: source.length > DEVTOOLS_MAX_OBJECT_CHARS,
    };
  }
  throw new Error(`Unknown DevTools action: ${action}`);
}

function _networkPatternMatches(url, patterns) {
  if (!patterns || !patterns.length) return true;
  return patterns.some(p => {
    const escaped = String(p).replace(/[.+?^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*');
    try { return new RegExp(`^${escaped}$`).test(url); } catch (_) { return false; }
  });
}

function _normalizedResearchCaptureHints(rawHints) {
  const hints = [];
  for (const raw of Array.isArray(rawHints) ? rawHints.slice(0, 5) : []) {
    if (!raw || !['GET', 'HEAD', 'POST', 'PUT', 'PATCH', 'DELETE'].includes(String(raw.method))) continue;
    let origin;
    try {
      const parsed = new URL(String(raw.origin || ''));
      if (!['http:', 'https:'].includes(parsed.protocol) || parsed.origin !== String(raw.origin)) continue;
      origin = parsed.origin;
    } catch (_) { continue; }
    const pathTemplate = String(raw.pathTemplate || '');
    const segments = pathTemplate === '/' ? [] : pathTemplate.split('/').slice(1);
    if (!pathTemplate.startsWith('/') || pathTemplate.length > 512 ||
        segments.length > 24 || segments.some((segment) =>
          !/^(?:[a-z][a-z_-]{0,39}|\{segment\}|\{truncated\})$/.test(segment))) continue;
    hints.push({method: String(raw.method), origin, segments});
  }
  return hints;
}

function _networkCaptureMatchesHint(capture, row) {
  if (!capture.priorityHints.length) return false;
  let parsed;
  try { parsed = new URL(String(row.url || '')); } catch (_) { return false; }
  const actual = parsed.pathname.split('/').filter(Boolean);
  return capture.priorityHints.some((hint) => {
    if (hint.method !== String(row.method || 'GET').toUpperCase() || hint.origin !== parsed.origin) return false;
    const truncatedAt = hint.segments.indexOf('{truncated}');
    const expectedLength = truncatedAt >= 0 ? truncatedAt : hint.segments.length;
    if (actual.length < expectedLength || (truncatedAt < 0 && actual.length !== expectedLength)) return false;
    return hint.segments.slice(0, expectedLength).every(
      (segment, index) => segment === '{segment}' || segment === actual[index].toLowerCase());
  });
}

function _networkCaptureForTab(tabId) {
  const captureId = _networkCaptureByTab.get(Number(tabId));
  return captureId ? _networkCaptures.get(captureId) : null;
}

function _networkBodyTypeAllowed(type, mimeType) {
  const kind = String(type || '').toLowerCase();
  const mime = String(mimeType || '').toLowerCase();
  if (['image', 'media', 'font', 'stylesheet', 'script', 'document'].includes(kind)) {
    return false;
  }
  return kind === 'xhr' || kind === 'fetch' || kind === 'eventsource' ||
    !mime || /(?:json|text|xml|graphql|javascript)/i.test(mime);
}

function _decodeBase64Utf8(value) {
  const binary = atob(String(value || ''));
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
  return new TextDecoder('utf-8', { fatal: false }).decode(bytes);
}

async function _captureResponseBody(capture, row, encodedDataLength) {
  const fullSizeHint = Math.max(0, Number(encodedDataLength) || 0);
  if (fullSizeHint > NETWORK_CAPTURE_MAX_BODY_CHARS) {
    row.responseBodyTruncated = true;
    row.responseBodyFullSize = fullSizeHint;
    capture.droppedBodies++;
    return;
  }
  const priority = _networkCaptureMatchesHint(capture, row);
  const ceiling = priority ? NETWORK_CAPTURE_MAX_TOTAL_BODY_CHARS :
    NETWORK_CAPTURE_MAX_TOTAL_BODY_CHARS - capture.priorityReserveChars;
  const remaining = ceiling - capture.totalBodyChars;
  if (remaining <= 0) {
    row.responseBodyTruncated = true;
    row.responseBodyFullSize = fullSizeHint || null;
    capture.droppedBodies++;
    return;
  }
  try {
    const response = await chrome.debugger.sendCommand(
      capture.target, 'Network.getResponseBody', { requestId: row.requestId });
    let text = response && response.body ? String(response.body) : '';
    if (response && response.base64Encoded) text = _decodeBase64Utf8(text);
    // A missing MIME type may still be a JSON API.  Refuse obvious binary
    // content before it enters the transient result envelope.
    if (!text || text.includes('\u0000')) return;
    text = redactSensitiveText(text);
    const allowed = Math.max(0, Math.min(
      NETWORK_CAPTURE_MAX_BODY_CHARS, remaining));
    const fullSize = text.length;
    if (fullSize > allowed) {
      text = text.slice(0, allowed);
      row.responseBodyTruncated = true;
      row.responseBodyFullSize = fullSize;
    }
    row.responsePreview = text;
    capture.totalBodyChars += text.length;
    if (priority) capture.priorityBodyMatches++;
    capture.lastActivityAt = Date.now();
  } catch (error) {
    // Bodies can be unavailable for redirects, cached entries, preflight or a
    // response evicted from CDP's bounded buffer.  Metadata remains useful and
    // the failure is intentionally not promoted to a page-fetch failure.
    row.bodyError = String((error && error.message) || error || 'body unavailable').slice(0, 160);
  }
}

function _onNetworkDebuggerEvent(source, method, params) {
  const capture = _networkCaptureForTab(source && source.tabId);
  if (!capture || !capture.cdpAttached || capture.stopping) return;
  capture.lastActivityAt = Date.now();
  if (!source.sessionId) _observeDocumentNetworkEvent(capture, method, params);
  if (method === 'Network.requestWillBeSent') {
    if (!capture.requestMethods.has(String(params.requestId)) &&
        capture.requestMethods.size >= NETWORK_CAPTURE_MAX_TRACKED_REQUESTS) {
      const oldest = capture.requestMethods.keys().next().value;
      capture.requestMethods.delete(oldest);
    }
    capture.requestMethods.set(
      String(params.requestId), String((params.request && params.request.method) || 'GET'));
    return;
  }
  if (method === 'Network.webSocketCreated') {
    const url = String(params.url || '');
    if (_networkPatternMatches(url, capture.patterns)) {
      if (capture.webSocketUrls.size >= NETWORK_CAPTURE_MAX_WEBSOCKET_FRAMES) {
        capture.webSocketUrls.delete(capture.webSocketUrls.keys().next().value);
      }
      capture.webSocketUrls.set(String(params.requestId), url);
    }
    return;
  }
  if (method === 'Network.webSocketFrameReceived') {
    const requestId = String(params.requestId || '');
    const url = capture.webSocketUrls.get(requestId) || '';
    const frame = params.response || {};
    if (!url || Number(frame.opcode) !== 1) return;
    if (capture.webSocketFrameCount >= NETWORK_CAPTURE_MAX_WEBSOCKET_FRAMES ||
        capture.responses.length >= NETWORK_CAPTURE_MAX_ENTRIES) {
      capture.droppedEntries++;
      return;
    }
    let text = String(frame.payloadData || '');
    if (!text || text.includes('\u0000')) return;
    text = redactSensitiveText(text);
    // WebSocket frames are unhinted evidence, so they cannot consume the
    // response-body reserve held for previously observed HTTP endpoints.
    const remaining = NETWORK_CAPTURE_MAX_TOTAL_BODY_CHARS -
      capture.priorityReserveChars - capture.totalBodyChars;
    if (remaining <= 0) {
      capture.droppedBodies++;
      return;
    }
    const fullSize = text.length;
    const allowed = Math.min(NETWORK_CAPTURE_MAX_BODY_CHARS, remaining);
    const truncated = fullSize > allowed;
    if (truncated) {
      text = text.slice(0, allowed);
      capture.droppedBodies++;
    }
    capture.responses.push({
      url: redactUrlSecrets(url), method: 'WS', status: 101, responseStatus: 101,
      contentType: 'application/websocket+json',
      responseContentType: 'application/websocket+json', type: 'WebSocket',
      responsePreview: text, responseBodyTruncated: truncated,
      responseBodyFullSize: truncated ? fullSize : undefined,
      timestamp: Date.now(),
    });
    capture.totalBodyChars += text.length;
    capture.webSocketFrameCount++;
    capture.lastActivityAt = Date.now();
    return;
  }
  if (method === 'Network.webSocketClosed') {
    capture.webSocketUrls.delete(String(params.requestId || ''));
    return;
  }
  if (method === 'Network.responseReceived') {
    const response = params.response || {};
    const url = String(response.url || '');
    if (!_networkPatternMatches(url, capture.patterns) ||
        !_networkBodyTypeAllowed(params.type, response.mimeType)) return;
    if (capture.responses.length >= NETWORK_CAPTURE_MAX_ENTRIES) {
      capture.droppedEntries++;
      return;
    }
    const row = {
      requestId: String(params.requestId),
      url,
      method: capture.requestMethods.get(String(params.requestId)) || 'GET',
      status: Number(response.status) || 0,
      responseStatus: Number(response.status) || 0,
      contentType: String(response.mimeType || ''),
      responseContentType: String(response.mimeType || ''),
      type: String(params.type || ''),
      fromCache: !!response.fromDiskCache || !!response.fromPrefetchCache,
      timestamp: Date.now(),
    };
    capture.responses.push(row);
    capture.responseByRequest.set(row.requestId, row);
    return;
  }
  if (method === 'Network.loadingFinished') {
    const requestId = String(params.requestId);
    const row = capture.responseByRequest.get(requestId);
    capture.responseByRequest.delete(requestId);
    capture.requestMethods.delete(requestId);
    if (!row) return;
    // Serialize body reads so every request observes the updated shared byte
    // budget. Concurrent getResponseBody calls could otherwise each reserve
    // the same remaining 1 MiB and exceed the personal-computer budget.
    const pending = capture.bodyCaptureTail.then(
      () => _captureResponseBody(capture, row, params.encodedDataLength));
    capture.bodyCaptureTail = pending.catch(() => {});
    capture.pendingBodies.add(pending);
    pending.finally(() => capture.pendingBodies.delete(pending));
    return;
  }
  if (method === 'Network.loadingFailed') {
    const requestId = String(params.requestId);
    capture.responseByRequest.delete(requestId);
    capture.requestMethods.delete(requestId);
  }
}

function _onNetworkDebuggerDetach(source, reason) {
  const capture = _networkCaptureForTab(source && source.tabId);
  if (!capture) return;
  capture.cdpAttached = false;
  capture.detachReason = String(reason || 'detached').slice(0, 120);
}

function _onNetworkCompleted(details) {
  for (const capture of _networkCaptures.values()) {
    // CDP owns the richer path. webRequest is only the explicit fallback when
    // DevTools or another extension already holds the debugger attachment.
    if (capture.cdpAttached) continue;
    if (details.tabId !== capture.tabId || !_networkPatternMatches(details.url, capture.patterns)) continue;
    if (capture.responses.length >= NETWORK_CAPTURE_MAX_ENTRIES) {
      capture.droppedEntries++;
      continue;
    }
    capture.responses.push({
      url: details.url, status: details.statusCode,
      responseStatus: details.statusCode, method: details.method,
      type: details.type, fromCache: !!details.fromCache,
      timestamp: details.timeStamp,
    });
    capture.lastActivityAt = Date.now();
  }
}

function _publicNetworkSnapshot(capture) {
  if (!capture) return { responses: [], capturedAt: Date.now() };
  return {
    responses: capture.responses.map((row) => {
      const clean = Object.assign({}, row);
      if (clean.url) clean.url = redactUrlSecrets(clean.url);
      delete clean.requestId;
      delete clean.bodyError;
      return clean;
    }),
    capturedAt: Date.now(),
    startedAt: capture.startedAt,
    bodyCapture: !!capture.everCdpAttached,
    droppedEntries: capture.droppedEntries,
    droppedBodies: capture.droppedBodies,
    webSocketFrameCount: capture.webSocketFrameCount,
    totalBodyChars: capture.totalBodyChars,
    priorityHintCount: capture.priorityHints.length,
    priorityBodyMatches: capture.priorityBodyMatches,
    priorityReserveChars: capture.priorityReserveChars,
    consoleEntries: Array.isArray(capture.consoleEntries)
      ? capture.consoleEntries.slice(0, DEVTOOLS_MAX_LOG_ENTRIES) : [],
    droppedConsoleEntries: Number(capture.droppedConsoleEntries) || 0,
    pageUrl: capture.pageUrl || '',
    ...(capture.attachError ? { captureError: capture.attachError } : {}),
  };
}

function _rememberNetworkSnapshot(tabId, snapshot) {
  const key = Number(tabId);
  if (!key || !snapshot) return;
  _recentNetworkByTab.delete(key);
  _recentNetworkByTab.set(key, snapshot);
  while (_recentNetworkByTab.size > NETWORK_CAPTURE_RECENT_TABS) {
    const oldest = _recentNetworkByTab.keys().next().value;
    _recentNetworkByTab.delete(oldest);
  }
}

async function cmdNetworkCaptureStart(params) {
  return _startNetworkCapture(params);
}

async function _startNetworkCapture(params, { allowInertBlank = false } = {}) {
  const tab = await chrome.tabs.get(Number(params.tabId));
  const isAllowedInertBlank = allowInertBlank && tab.url === 'about:blank';
  if (tab.url && isProtectedUrl(tab.url) && !isAllowedInertBlank) {
    throw new Error(`Cannot capture protected page: ${tab.url}`);
  }
  await _assertExpectedDomain(params, tab);
  const captureBodies = params.captureBodies === true;
  const priorityHints = _normalizedResearchCaptureHints(params.captureHints);
  const priorBodyCapture = _networkCaptureByTab.get(Number(params.tabId));
  if (captureBodies && priorBodyCapture) {
    await _stopNetworkCaptureInternal(priorBodyCapture, { remember: true });
  }
  _reapIdleNetworkCaptures();
  const captureId = crypto.randomUUID();
  const capture = {
    captureId, tabId: Number(params.tabId),
    target: { tabId: Number(params.tabId) },
    patterns: Array.isArray(params.urlPatterns) ? params.urlPatterns : [],
    responses: [], responseByRequest: new Map(), requestMethods: new Map(),
    documentRequests: new Map(),
    webSocketUrls: new Map(),
    pendingBodies: new Set(), totalBodyChars: 0, droppedEntries: 0,
    droppedBodies: 0, webSocketFrameCount: 0,
    startedAt: Date.now(), lastActivityAt: Date.now(),
    bodyCaptureTail: Promise.resolve(), pageUrl: '', captureBodies,
    priorityHints, priorityBodyMatches: 0,
    priorityReserveChars: priorityHints.length ? NETWORK_CAPTURE_HINT_RESERVE_CHARS : 0,
    cdpAttached: false, everCdpAttached: false, stopping: false,
    cdpLease: null,
    consoleEntries: [], consoleChars: 0, droppedConsoleEntries: 0,
  };
  _networkCaptures.set(captureId, capture);
  if (captureBodies) _networkCaptureByTab.set(capture.tabId, captureId);
  if (!_networkListenerInstalled) {
    chrome.webRequest.onCompleted.addListener(_onNetworkCompleted, {urls: ['<all_urls>']});
    _networkListenerInstalled = true;
  }
  if (captureBodies) {
    try {
      capture.cdpLease = await _acquireCdp(
        capture.tabId, `network-capture:${capture.captureId}`);
      if (capture.stopping) throw new Error('Network capture already stopped');
      capture.target = capture.cdpLease.target;
      capture.cdpAttached = true;
      capture.everCdpAttached = true;
      await _runWithCdpLease(capture.cdpLease, async () => {
        await _enableCdpDomain(capture.cdpLease, 'Network', {
          maxTotalBufferSize: 2 * 1024 * 1024,
          maxResourceBufferSize: 512 * 1024,
          maxPostDataSize: 0,
        });
        // Capture console/errors over the same pre-navigation lifetime. These
        // entries are bounded separately and exposed only on explicit
        // DevTools reads; normal network rendering ignores them.
        await _enableCdpDomain(capture.cdpLease, 'Runtime');
        await _enableCdpDomain(capture.cdpLease, 'Log');
      });
    } catch (error) {
      capture.attachError = String(
        (error && error.message) || error || 'CDP attach failed').slice(0, 200);
      capture.cdpAttached = false;
      if (capture.cdpLease) {
        await _releaseCdp(capture.cdpLease).catch(() => {});
        capture.cdpLease = null;
      }
      console.warn('[NetworkCapture] CDP body capture unavailable; URL metadata only:',
                   capture.attachError);
    }
  }
  try {
    if (capture.stopping) throw new Error('Network capture already stopped');
    return {captureId, page: await cmdPageState(params)};
  } catch (error) {
    await _stopNetworkCaptureInternal(captureId, {remember: false}).catch(() => {});
    throw error;
  }
}

function _reapIdleNetworkCaptures(now = Date.now()) {
  for (const capture of Array.from(_networkCaptures.values())) {
    const idleFor = now - (capture.lastActivityAt || capture.startedAt || 0);
    const age = now - (capture.startedAt || now);
    if (idleFor < NETWORK_CAPTURE_REAP_IDLE_MS &&
        age < NETWORK_CAPTURE_REAP_MAX_AGE_MS) continue;
    console.warn('[NetworkCapture] reaping stuck capture:', capture.captureId,
                 {tabId: capture.tabId, idleFor, age});
    _stopNetworkCaptureInternal(capture.captureId, { remember: true }).catch(() => {});
  }
}

async function _stopNetworkCaptureInternal(captureId, { remember = true } = {}) {
  const key = String(captureId || '');
  const capture = _networkCaptures.get(key);
  if (!capture) return { responses: [], capturedAt: Date.now() };
  capture.stopping = true;
  if (capture.pendingBodies.size) {
    await Promise.race([
      Promise.allSettled(Array.from(capture.pendingBodies)),
      new Promise((resolve) => setTimeout(resolve, 1500)),
    ]);
  }
  if (capture.cdpAttached) {
    try {
      await _runWithCdpLease(capture.cdpLease, () =>
        _disableCdpDomain(capture.cdpLease, 'Network'));
    } catch (_) {}
  }
  if (capture.cdpLease) {
    await _releaseCdp(capture.cdpLease).catch(() => {});
    capture.cdpLease = null;
  }
  try {
    const tab = await chrome.tabs.get(capture.tabId);
    capture.pageUrl = String((tab && tab.url) || '');
  } catch (_) {
    capture.pageUrl = '';
  }
  _networkCaptures.delete(key);
  if (_networkCaptureByTab.get(capture.tabId) === key) {
    _networkCaptureByTab.delete(capture.tabId);
  }
  if (!_networkCaptures.size && _networkListenerInstalled) {
    chrome.webRequest.onCompleted.removeListener(_onNetworkCompleted);
    _networkListenerInstalled = false;
  }
  const snapshot = _publicNetworkSnapshot(capture);
  if (remember && capture.captureBodies) {
    _rememberNetworkSnapshot(capture.tabId, snapshot);
    _rememberDevtoolsSnapshot(capture.tabId, {
      url: snapshot.pageUrl || '',
      entries: snapshot.consoleEntries || [],
      droppedEntries: snapshot.droppedConsoleEntries || 0,
      capturedAt: snapshot.capturedAt,
    });
  }
  return snapshot;
}

async function cmdNetworkCaptureStop(params) {
  const captureId = String(params.captureId || '');
  const snapshot = await _stopNetworkCaptureInternal(captureId, { remember: true });
  return Object.assign({ captureId, stoppedAt: Date.now() }, snapshot);
}

function _pageStabilitySignature() {
  const body = document.body;
  const root = document.documentElement;
  return {
    readyState: document.readyState,
    textLength: body ? (body.textContent || '').length : 0,
    elementCount: body ? body.getElementsByTagName('*').length : 0,
    scrollHeight: root ? root.scrollHeight : 0,
    resourceCount: performance.getEntriesByType('resource').length,
  };
}

async function _waitForCapturedPageSettle(tabId, captureId, timeoutMs) {
  const maxWait = Math.max(600, Math.min(
    NETWORK_CAPTURE_SETTLE_MAX_MS, Math.floor((Number(timeoutMs) || 15000) / 3)));
  const deadline = Date.now() + maxWait;
  let priorSignature = '';
  let stableReads = 0;
  while (Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 250));
    const capture = _networkCaptures.get(String(captureId || ''));
    if (!capture) return;
    let signature = '';
    try {
      const results = await chrome.scripting.executeScript({
        target: { tabId: Number(tabId) }, func: _pageStabilitySignature,
      });
      signature = JSON.stringify(results && results[0] && results[0].result || {});
    } catch (_) {
      stableReads = 0;
      continue;
    }
    stableReads = signature === priorSignature ? stableReads + 1 : 0;
    priorSignature = signature;
    const idleFor = Date.now() - capture.lastActivityAt;
    if (stableReads >= 2 && idleFor >= NETWORK_CAPTURE_IDLE_MS) return;
  }
}

async function cmdWaitDownload(params, connection = bridgeConnection()) {
  const downloadId = Number(params.downloadId);
  const timeoutMs = Math.max(1000, Math.min(120000, Number(params.timeoutMs) || 60000));
  const current = await chrome.downloads.search({id: downloadId});
  if (!current.length) throw new Error(`Download ${downloadId} not found`);
  if (current[0].state === 'complete') {
    return {...current[0], location: 'device_downloads', clientId: connection.clientId};
  }
  if (current[0].state === 'interrupted') throw new Error(current[0].error || 'Download interrupted');
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      chrome.downloads.onChanged.removeListener(listener);
      reject(new Error(`Download ${downloadId} timed out`));
    }, timeoutMs);
    const listener = async (delta) => {
      if (delta.id !== downloadId || !delta.state) return;
      if (delta.state.current === 'complete') {
        clearTimeout(timer); chrome.downloads.onChanged.removeListener(listener);
        const rows = await chrome.downloads.search({id: downloadId});
        resolve({
          ...(rows[0] || {id: downloadId, state: 'complete'}),
          location: 'device_downloads', clientId: connection.clientId,
        });
      } else if (delta.state.current === 'interrupted') {
        clearTimeout(timer); chrome.downloads.onChanged.removeListener(listener);
        reject(new Error('Download interrupted'));
      }
    };
    chrome.downloads.onChanged.addListener(listener);
  });
}

async function cmdNotify(params) {
  const id = await chrome.notifications.create({
    type: 'basic',
    iconUrl: params.iconUrl || 'data:image/svg+xml,<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><text y=".9em" font-size="90">✦</text></svg>',
    title: params.title || 'Tofu',
    message: params.message || '',
    priority: params.priority || 0,
  });
  return { notificationId: id };
}

// ══════════════════════════════════════════
//  Utility (isProtectedUrl & isBinaryAssetUrl live in worker/security-guards.js)
// ══════════════════════════════════════════

function _monotonicNowMs() {
  if (typeof performance !== 'undefined' && performance
      && typeof performance.now === 'function') {
    return performance.now();
  }
  return Date.now();
}

function _urlForDiagnostic(value) {
  try {
    const parsed = new URL(String(value || ''));
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
      return `${parsed.protocol || 'unknown:'}[redacted]`;
    }
    const hasCapabilityParts = (
      parsed.username || parsed.password || parsed.pathname !== '/'
      || parsed.search || parsed.hash);
    return `${parsed.protocol}//${parsed.host}/${hasCapabilityParts ? '…' : ''}`;
  } catch (_) {
    return '[invalid-url]';
  }
}

function _textForDiagnostic(value) {
  return String(value && value.message || value || '')
    .replace(/https?:\/\/[^\s'"<>\\]+/gi, (url) => _urlForDiagnostic(url))
    .replace(/[\r\n\t]+/g, ' ')
    .slice(0, 240);
}

function updateBadge(state) {
  const colors = { on: '#4CAF50', error: '#f44336', off: '#9E9E9E', repair: '#FF9800' };
  const texts = { on: 'ON', error: 'ERR', off: 'OFF', repair: 'KEY' };
  try {
    chrome.action.setBadgeBackgroundColor({ color: colors[state] || '#9E9E9E' });
    chrome.action.setBadgeText({ text: texts[state] || '' });
  } catch {}
}

// ══════════════════════════════════════════
//  Popup Communication
// ══════════════════════════════════════════

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (msg.type === 'getStatus') {
    sendResponse({
      ...bridgeTransport.status(),
      ...bridgeCommands.status(),
      serverUrl: SERVER_URL,
      savedServers: [...SAVED_SERVERS],
      clientId: CLIENT_ID,
      hasBridgeSecret: !!BRIDGE_SECRET,
      resultQueue: bridgeOutbox.size,
      repairBusy: _repairInFlight,
    });
    return true;
  }
  if (msg.type === 'setServer') {
    configureServer(msg.url).then((result) => {
      if (result && result.ok) {
        sendResponse({
          ...result,
          hasBridgeSecret: !!BRIDGE_SECRET,
          savedServers: [...SAVED_SERVERS],
        });
      } else {
        sendResponse(result);
      }
    });
    return true;   // async sendResponse
  }
  if (msg.type === 'setBridgeSecret') {
    const trimmed = typeof msg.secret === 'string' ? msg.secret.trim() : '';
    if (trimmed && !SERVER_URL) {
      sendResponse({ ok: false, error: 'Save a server address before setting a bridge key.', hasBridgeSecret: false });
      return true;
    }
    setBridgeSecret(msg.secret);
    // Trigger a poll attempt soon so the user sees the new auth state.
    sendResponse({ ok: true, hasBridgeSecret: !!BRIDGE_SECRET });
    return true;
  }
  if (msg.type === 'repairNow') {
    // The popup's one-click repair — a real user gesture, so the ladder may
    // open a FOREGROUND Tofu tab (a dead SSO session is re-signed-in there;
    // the mint then completes on the next run).
    attemptAutoRepair({ forceTab: true })
      .then((ok) => sendResponse({ ok }));
    return true;   // async sendResponse
  }
  if (msg.type === 'toggle') {
    if (bridgeTransport.isRunning()) {
      stopPolling();
      updateBadge('off');
      sendResponse({ pollActive: false });
      return true;
    }
    if (!SERVER_URL) {
      sendResponse({
        pollActive: false,
        error: 'Save a Tofu server address before resuming.',
      });
      return true;
    }
    startPolling();
    sendResponse({ pollActive: bridgeTransport.isRunning() });
    return true;
  }
});

// Initialize
updateBadge('off');
init();
