/**
 * Capability & Authorization Management Center (`#settingsTab_access`),
 * lazily loaded under Settings → Capabilities (`capabilities: ['access', 'search', 'translate', 'speech']`).
 *
 * Reuses existing single-authority stores and APIs (zero duplicate state machines):
 *  - Fleet-Wide Device & Node Capability Matrix (`getDevicesStore()` + owner-wide rev CAS)
 *  - Autonomous Worker & Resource Charter (`GET/PUT /api/v4/resources/charter`, incl. desktop_nodes & personal_browser_domains)
 *  - Web, Network & Browser Boundaries (`Api.browser.*` + Fabric `network_exports` / `delegated_public_web`)
 *  - OS Sandbox, Tool & Channel Governance Posture (`GET /api/v4/server-config`, `Api.tools.inventory()`)
 *  - Access Tokens & Credentials Overview (`Api.keys.list()` / `Api.keys.revoke()`)
 */
import { errorMessage } from '../../api/errors';
import type { ApiKeyRow, KeysEndpoints } from '../../api/endpoint-registry/keys';
import { goToWorkspace } from '../../application-shell/page-host';
import { featureRegistry } from '../../feature-registry';
import { t } from '../../i18n';
import { createAlert, createButton, createChoice, createSpinner, toast } from '../../ui';
import { el } from '../devices/dom';
import { openDeviceDrawer } from '../devices/drawer';
import type { ResourceCharter, ResourceCharterPatchPayload, ResourceStrategy } from '../devices/hub-model';
import { deviceDisplayName, kindShortLabel, stateLabel, tierLabel, tierLongLabel } from '../devices/labels';
import type { DevicesSnapshot, DevicesStore } from '../devices/live';
import { PRESETS, TIERS, type DeviceRow } from '../devices/model';
import { openDevicesOverlay } from '../devices/navigation';
import { ensureRelay } from '../devices/relay';
import { getDevicesStore } from '../devices/shell';
import type { ToolInventorySnapshot } from './tools-inventory';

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
  clientProtocolVersion?: number;
  capabilities?: string[];
}

interface BrowserAdaptersPayload {
  count?: number;
  available_count?: number;
}

interface BrowserWriteGrant {
  domain?: string;
  client_id?: string;
  profile?: string;
}

interface BrowserAccessPayload {
  read_denied_domains?: string[];
  write_grants?: BrowserWriteGrant[];
}

interface BrowserEndpoints {
  status(): Promise<BrowserStatusPayload | null>;
  adapters(): Promise<BrowserAdaptersPayload | null>;
  access(): Promise<BrowserAccessPayload | null>;
  updateAccess(body: Record<string, unknown>): Promise<BrowserAccessPayload | null>;
}

interface SandboxPosture {
  mode?: string;
  mechanism?: string;
  active?: boolean;
  available?: boolean;
  platform?: string;
}

interface ServerConfigWithSandbox {
  sandbox?: SandboxPosture | null;
  [key: string]: unknown;
}

interface AccessRuntime {
  Api?: {
    browser?: BrowserEndpoints;
    keys?: KeysEndpoints;
    tools?: { inventory(options?: { signal?: AbortSignal }): Promise<ToolInventorySnapshot | null> };
    serverConfig?: { get(options?: { signal?: AbortSignal }): Promise<ServerConfigWithSandbox | null> };
  };
  _serverConfig?: ServerConfigWithSandbox | null;
  closeSettings?: () => void;
  switchSettingsTab?: (tabId: string) => void;
  jumpToSetting?: (key: string) => void;
  openBrowserExtensionModal?: (options?: { browserUpgrade?: boolean }) => void;
  showConfirm?: (message: string, opts?: { danger?: boolean }) => Promise<boolean>;
}

interface AccessCenterState {
  loadingAux: boolean;
  devices: DevicesSnapshot | null;
  charter: ResourceCharter | null;
  charterInherited: boolean;
  charterUnavailable: boolean;
  savingCharter: boolean;
  browserStatus: BrowserStatusPayload | null;
  browserAdapters: BrowserAdaptersPayload | null;
  browserAccess: BrowserAccessPayload | null;
  browserBusy: boolean;
  serverConfig: ServerConfigWithSandbox | null;
  toolsInventory: ToolInventorySnapshot | null;
  keys: ApiKeyRow[];
  revokingKeyId: string | null;
  pendingCeilings: Set<string>;
}

const STRATEGIES: ReadonlyArray<{
  id: ResourceStrategy;
  labelKey:
    | 'devicesPage.hub.strategy.freeFirst'
    | 'devicesPage.hub.strategy.balanced'
    | 'devicesPage.hub.strategy.qualityFirst'
    | 'devicesPage.hub.strategy.localPrivate';
}> = [
  { id: 'free_first', labelKey: 'devicesPage.hub.strategy.freeFirst' },
  { id: 'balanced', labelKey: 'devicesPage.hub.strategy.balanced' },
  { id: 'quality_first', labelKey: 'devicesPage.hub.strategy.qualityFirst' },
  { id: 'local_private', labelKey: 'devicesPage.hub.strategy.localPrivate' },
];

let state: AccessCenterState = initialState();
let generation = 0;
let activeDoc: Document = document;
let abortController: AbortController | null = null;
let unsubscribeStore: (() => void) | null = null;
let languageListener: (() => void) | null = null;
let closeDrawer: (() => void) | null = null;

function initialState(): AccessCenterState {
  return {
    loadingAux: false,
    devices: null,
    charter: null,
    charterInherited: false,
    charterUnavailable: false,
    savingCharter: false,
    browserStatus: null,
    browserAdapters: null,
    browserAccess: null,
    browserBusy: false,
    serverConfig: null,
    toolsInventory: null,
    keys: [],
    revokingKeyId: null,
    pendingCeilings: new Set(),
  };
}

function runtime(): AccessRuntime {
  return featureRegistry as unknown as AccessRuntime;
}

function jumpTab(tabKey: string): void {
  const rt = runtime();
  if (typeof rt.jumpToSetting === 'function') {
    rt.jumpToSetting(tabKey);
  } else {
    rt.switchSettingsTab?.(tabKey);
  }
}

function openResourcesWorkspace(subPath = ''): void {
  runtime().closeSettings?.();
  if (subPath) openDevicesOverlay(subPath);
  else goToWorkspace('resources');
}

function confirmDanger(message: string): Promise<boolean> {
  const fn = runtime().showConfirm;
  if (typeof fn === 'function') return fn(message, { danger: true });
  return Promise.resolve(true);
}

export function normalizeDomainChip(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return '';
  if (/^https?:\/\//i.test(trimmed)) {
    try {
      return new URL(trimmed).hostname.toLowerCase();
    } catch {
      return '';
    }
  }
  return trimmed.replace(/\/.*$/, '').replace(/^www\./i, '').toLowerCase();
}

function formatEpoch(epoch: number | null | undefined, emptyLabel = '—'): string {
  if (!epoch || !Number.isFinite(epoch)) return emptyLabel;
  const ms = epoch > 1e12 ? epoch : epoch * 1000;
  try {
    return new Date(ms).toLocaleString();
  } catch {
    return String(epoch);
  }
}

function computeToolCounts(inv: ToolInventorySnapshot | null): {
  total: number;
  writeGated: number;
  mcp: number;
} {
  if (!inv) return { total: 0, writeGated: 0, mcp: 0 };
  let enumerated = 0;
  let writeGated = 0;
  let mcp = 0;
  for (const group of inv.groups ?? []) {
    for (const family of group.families ?? []) {
      for (const tool of family.tools ?? []) {
        enumerated += 1;
        if (tool.write) writeGated += 1;
        if (tool.server) mcp += 1;
      }
      for (const tool of family.mcp_tools ?? []) {
        enumerated += 1;
        if (tool.write) writeGated += 1;
        mcp += 1;
      }
    }
  }
  return {
    total: typeof inv.totals?.tools === 'number' ? inv.totals.tools : enumerated,
    writeGated,
    mcp,
  };
}

function sharedFoldersText(row: DeviceRow): string {
  if (!row.shareRoots.length) return t('settings.access.sharedFoldersNone');
  const shown = row.shareRoots.slice(0, 2).join(', ');
  const suffix = row.shareRoots.length > 2 ? ` (+${row.shareRoots.length - 2})` : '';
  return t('settings.access.sharedFolders', { folders: shown + suffix });
}

function openNodeDrawer(store: DevicesStore, rowKey: string): void {
  closeDrawer?.();
  closeDrawer = openDeviceDrawer(
    store,
    rowKey,
    {
      ensureRelay: () => ensureRelay(),
      openBrowserAccess: () => { jumpTab('search'); },
      openPairing: (nodeId) => {
        openResourcesWorkspace(nodeId ? `resources/add/${encodeURIComponent(nodeId)}` : 'resources/add');
      },
    },
    () => { closeDrawer = null; },
  );
}

async function runCeilingMutation(
  key: string,
  action: () => Promise<void>,
  successMessage?: string,
): Promise<void> {
  state.pendingCeilings.add(key);
  render(activeDoc);
  try {
    await action();
    if (successMessage) toast(successMessage, { variant: 'success' });
  } catch (err) {
    toast(t('devicesPage.error.save', { message: errorMessage(err) }), { variant: 'error' });
  } finally {
    state.pendingCeilings.delete(key);
    render(activeDoc);
  }
}

async function saveCharterPatch(store: DevicesStore, patch: ResourceCharterPatchPayload): Promise<void> {
  if (!store.client.saveResourceCharter || state.savingCharter) return;
  const currentGen = generation;
  state.savingCharter = true;
  render(activeDoc);
  const payload: ResourceCharterPatchPayload = typeof state.charter?.version === 'number'
    ? { ...patch, expected_version: state.charter.version }
    : patch;
  try {
    const res = await store.client.saveResourceCharter(payload);
    if (currentGen !== generation) return;
    if (res?.charter) {
      state.charter = res.charter;
      state.charterInherited = Boolean(res.inherited_from_global);
      state.charterUnavailable = false;
    }
    toast(t('settings.access.charterSaved'), { variant: 'success' });
    void store.refresh();
  } catch (err) {
    if (currentGen === generation) {
      toast(t('devicesPage.error.save', { message: errorMessage(err) }), { variant: 'error' });
      // Refresh authoritative charter state on conflict/failure so subsequent edits carry current version.
      if (store.client.getResourceCharter) {
        void store.client.getResourceCharter(undefined, abortController?.signal)
          .then((fresh) => {
            if (currentGen !== generation || !fresh?.charter) return;
            state.charter = fresh.charter;
            state.charterInherited = Boolean(fresh.inherited_from_global);
            render(activeDoc);
          })
          .catch(() => {});
      }
    }
  } finally {
    if (currentGen === generation) {
      state.savingCharter = false;
      render(activeDoc);
    }
  }
}

async function reloadBrowserBoundaries(currentGen: number): Promise<void> {
  const api = runtime().Api?.browser;
  if (!api) return;
  const [statusRes, adaptersRes, accessRes] = await Promise.allSettled([
    api.status(),
    api.adapters(),
    api.access(),
  ]);
  if (currentGen !== generation) return;
  state.browserStatus = statusRes.status === 'fulfilled' ? (statusRes.value ?? null) : null;
  state.browserAdapters = adaptersRes.status === 'fulfilled' ? (adaptersRes.value ?? null) : null;
  state.browserAccess = accessRes.status === 'fulfilled' ? (accessRes.value ?? null) : null;
}

async function mutateBrowserAccess(body: Record<string, unknown>): Promise<void> {
  const api = runtime().Api?.browser;
  if (!api || state.browserBusy) return;
  const currentGen = generation;
  state.browserBusy = true;
  render(activeDoc);
  try {
    const updated = await api.updateAccess(body);
    if (currentGen !== generation) return;
    if (updated) {
      state.browserAccess = updated;
    } else {
      await reloadBrowserBoundaries(currentGen);
    }
  } catch (err) {
    if (currentGen === generation) {
      toast(t('devicesPage.error.save', { message: errorMessage(err) }), { variant: 'error' });
    }
  } finally {
    if (currentGen === generation) {
      state.browserBusy = false;
      render(activeDoc);
    }
  }
}

async function handleRevokeKey(key: ApiKeyRow): Promise<void> {
  const api = runtime().Api?.keys;
  if (!api || state.revokingKeyId) return;
  const ok = await confirmDanger(t('settings.integrations.patRevokeConfirm', { name: key.name }));
  if (!ok) return;
  const currentGen = generation;
  state.revokingKeyId = key.id;
  render(activeDoc);
  try {
    await api.revoke(key.id);
    if (currentGen !== generation) return;
    state.keys = state.keys.filter((item) => item.id !== key.id);
    toast(t('settings.integrations.patRevoked'), { variant: 'success' });
  } catch (err) {
    if (currentGen === generation) {
      toast(t('devicesPage.error.save', { message: errorMessage(err) }), { variant: 'error' });
    }
  } finally {
    if (currentGen === generation) {
      state.revokingKeyId = null;
      render(activeDoc);
    }
  }
}

function renderHero(store: DevicesStore): HTMLElement {
  const hero = el('section', 'ac-hero');
  const copy = el('div', 'ac-hero__copy');
  copy.append(
    el('h3', 'ac-hero__title', t('settings.access.title')),
    el('p', 'ac-hero__desc', t('settings.access.subtitle')),
  );
  const actions = el('div', 'ac-hero__actions');
  actions.append(
    createButton({
      label: t('settings.clientRefresh'),
      variant: 'secondary',
      size: 'sm',
      onClick: () => {
        void store.refresh();
        void refreshAuxiliaryData(store);
      },
    }),
    createButton({
      label: t('settings.desktopPair'),
      variant: 'primary',
      size: 'sm',
      onClick: () => openResourcesWorkspace('resources/add'),
    }),
  );
  hero.append(copy, actions);
  return hero;
}

function renderFleetMatrixCard(store: DevicesStore): HTMLElement {
  const card = el('section', 'ac-card');
  card.id = 'accessFleetMatrixCard';
  const snapshot = state.devices;
  const head = el('div', 'ac-card__head');
  const titleWrap = el('div');
  titleWrap.append(
    el('h4', 'ac-card__title', t('settings.access.fleetTitle')),
    el('p', 'ac-card__desc', t('settings.access.fleetDesc')),
  );
  head.append(titleWrap);
  card.append(head);

  if (!snapshot || (snapshot.loading && !snapshot.fleet)) {
    card.append(createSpinner());
    return card;
  }

  const stalePermissions = snapshot.staleSources.includes('permissions');
  if (stalePermissions) {
    card.append(createAlert({ variant: 'warning', title: t('settings.access.stalePermissions') }).el);
  }

  const nodes = (snapshot.fleet?.rows ?? []).filter(
    (row) => row.kind === 'computer' || row.kind === 'server',
  );

  if (!nodes.length) {
    const empty = el('div', 'ac-empty');
    empty.append(el('p', 'ac-card__desc', t('settings.access.fleetEmpty')));
    const cta = el('div', 'ac-node-actions');
    cta.append(createButton({
      label: t('settings.desktopPair'),
      variant: 'primary',
      size: 'sm',
      onClick: () => openResourcesWorkspace('resources/add'),
    }));
    empty.append(cta);
    card.append(empty);
    return card;
  }

  // Render any active ceiling review conflict banners above the matrix
  for (const row of nodes) {
    const nodeId = row.nodeId;
    const review = nodeId ? snapshot.ceilingReviews.get(nodeId) : undefined;
    if (!nodeId || !review) continue;
    const banner = el('div', 'ac-review-banner');
    banner.dataset.ceilingReviewNode = nodeId;
    banner.append(
      createAlert({
        variant: 'error',
        title: `${deviceDisplayName(row)}: ${t('devicesPage.error.save', { message: review.message })}`,
      }).el,
    );
    const reviewActions = el('div', 'ac-review-actions');
    const perms = row.permissions;
    const hasUnsent = Object.keys(review.unsent).length > 0;
    if (hasUnsent && perms) {
      reviewActions.append(createButton({
        label: t('devicesPage.wizard.confirm'),
        variant: 'primary',
        size: 'sm',
        disabled: stalePermissions || Boolean(review.reading) || state.pendingCeilings.has(`review:${nodeId}`),
        onClick: () => void runCeilingMutation(
          `review:${nodeId}`,
          () => store.confirmCeilingReview(nodeId, review, perms.rev),
        ),
      }));
    }
    if (stalePermissions) {
      reviewActions.append(createButton({
        label: t('boot.retry'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => void store.refresh(),
      }));
    }
    reviewActions.append(createButton({
      label: t('devicesPage.cancel'),
      variant: 'ghost',
      size: 'sm',
      disabled: Boolean(review.reading),
      onClick: () => store.discardCeilingReview(nodeId, review),
    }));
    banner.append(reviewActions);
    card.append(banner);
  }

  const scroller = el('div', 'ac-matrix-scroll');
  const table = el('table', 'ac-matrix-table');
  const thead = el('thead');
  const hRow = el('tr');
  const nodeTh = el('th', '', t('settings.access.colNode'));
  nodeTh.scope = 'col';
  hRow.append(nodeTh);
  for (const tier of TIERS) {
    const th = el('th', '', tierLabel(tier));
    th.scope = 'col';
    th.title = tierLongLabel(tier);
    hRow.append(th);
  }
  thead.append(hRow);

  const tbody = el('tbody');
  for (const row of nodes) {
    const tr = el('tr');
    tr.dataset.accessNodeKey = row.key;
    const nodeId = row.nodeId;
    const perms = row.permissions;
    const review = nodeId ? snapshot.ceilingReviews.get(nodeId) : undefined;
    const canEdit = Boolean(
      nodeId && perms && Number.isSafeInteger(perms.rev) && row.state !== 'pending' && !stalePermissions && !review,
    );

    const nodeTd = el('th');
    nodeTd.scope = 'row';
    const nodeBox = el('div', 'ac-node-cell');
    const nodeHead = el('div', 'ac-node-head');
    nodeHead.append(
      el('span', 'ac-node-name', deviceDisplayName(row)),
      el('span', `ac-badge ${row.state === 'online' ? 'ac-badge--ok' : row.state === 'pending' || row.state === 'conflict' ? 'ac-badge--warn' : ''}`, stateLabel(row.state)),
      el('span', 'ac-badge', kindShortLabel(row.kind)),
    );
    if (row.isDefault) {
      nodeHead.append(el('span', 'ac-badge ac-badge--accent', t('settings.access.defaultBadge')));
    }
    if (row.inProcess) {
      nodeHead.append(el('span', 'ac-badge', t('settings.access.inProcessBadge')));
    }
    nodeBox.append(nodeHead, el('div', 'ac-node-folders', sharedFoldersText(row)));

    const actRow = el('div', 'ac-node-actions');
    if (nodeId && perms) {
      const allHomeOn = TIERS.every((tier) => tier === 'read' || Boolean(perms.home[tier]));
      const allHomeReadOnly = TIERS.every((tier) => tier === 'read' || !perms.home[tier]);
      const fullBtn = createButton({
        label: t('settings.access.presetFullTrust'),
        variant: 'secondary',
        size: 'sm',
        disabled: !canEdit || allHomeOn || state.pendingCeilings.has(`preset:${nodeId}`),
        onClick: () => void runCeilingMutation(
          `preset:${nodeId}`,
          () => store.setCeiling(nodeId, PRESETS.full, perms.rev),
          t('devicesPage.drawer.fullTrustSaved'),
        ),
      });
      fullBtn.dataset.accessPreset = 'full';
      fullBtn.dataset.nodeId = nodeId;
      const roBtn = createButton({
        label: t('settings.access.presetReadOnly'),
        variant: 'ghost',
        size: 'sm',
        disabled: !canEdit || allHomeReadOnly || state.pendingCeilings.has(`preset:${nodeId}`),
        onClick: () => void runCeilingMutation(
          `preset:${nodeId}`,
          () => store.setCeiling(nodeId, PRESETS.read, perms.rev),
          t('settings.access.presetReadOnlySaved'),
        ),
      });
      roBtn.dataset.accessPreset = 'read';
      roBtn.dataset.nodeId = nodeId;
      actRow.append(fullBtn, roBtn);
    }
    const detailsBtn = createButton({
      label: t('settings.access.detailsBtn'),
      variant: 'ghost',
      size: 'sm',
      onClick: () => openNodeDrawer(store, row.key),
    });
    detailsBtn.dataset.accessDetails = row.key;
    actRow.append(detailsBtn);
    nodeBox.append(actRow);
    nodeTd.append(nodeBox);
    tr.append(nodeTd);

    for (const tier of TIERS) {
      const td = el('td');
      const cell = el('div', 'ac-tier-cell');

      // 1. Home Ceiling row
      const homeLine = el('div', 'ac-tier-line');
      homeLine.append(el('span', 'ac-tier-key', t('settings.access.homeLabel')));
      const homeOn = tier === 'read' || Boolean(perms?.home[tier]);
      if (tier === 'read') {
        const floor = el('span', 'ac-badge ac-badge--ok', t('devicesPage.drawer.always'));
        floor.title = t('devicesPage.drawer.readFloor');
        homeLine.append(floor);
      } else if (nodeId && perms) {
        const opKey = `tier:${nodeId}:${tier}`;
        const choice = createChoice({
          type: 'switch',
          label: t('devicesPage.drawer.homeSwitch', { capability: tierLongLabel(tier) }),
          checked: homeOn,
          disabled: !canEdit || state.pendingCeilings.has(opKey) || state.pendingCeilings.has(`preset:${nodeId}`),
          onChange: (checked) => void runCeilingMutation(
            opKey,
            () => store.setCeilingTier(nodeId, tier, checked, perms.rev),
          ),
        });
        const input = choice.el.querySelector('input');
        if (input) {
          input.dataset.accessCeilingNode = nodeId;
          input.dataset.accessCeilingTier = tier;
        }
        homeLine.append(choice.el);
      } else {
        homeLine.append(el('span', 'ac-badge', '—'));
      }
      cell.append(homeLine);

      // 2. Device Switch badge
      const deviceLine = el('div', 'ac-tier-line');
      deviceLine.append(el('span', 'ac-tier-key', t('settings.access.deviceLabel')));
      const deviceOn = perms?.device ? perms.device[tier] : row.declared[tier] === true;
      deviceLine.append(el(
        'span',
        `ac-badge ${deviceOn ? 'ac-badge--ok' : ''}`,
        deviceOn ? t('devicesPage.drawer.effOn') : t('devicesPage.drawer.deviceOffShort'),
      ));
      cell.append(deviceLine);

      // 3. Effective verdict (home ∩ device)
      const effLine = el('div', 'ac-tier-line');
      effLine.append(el('span', 'ac-tier-key', t('settings.access.effectiveLabel')));
      const effectiveOn = perms ? perms.effective[tier] : null;
      if (effectiveOn === true) {
        effLine.append(el('span', 'ac-badge ac-badge--ok', t('devicesPage.drawer.effOn')));
      } else if (effectiveOn === false) {
        effLine.append(el(
          'span',
          `ac-badge ${homeOn ? 'ac-badge--warn' : ''}`,
          homeOn ? t('devicesPage.drawer.effDeviceOff') : t('devicesPage.drawer.effHomeOff'),
        ));
      } else {
        effLine.append(el('span', 'ac-badge', '—'));
      }
      cell.append(effLine);

      td.append(cell);
      tr.append(td);
    }

    tbody.append(tr);
  }
  table.append(thead, tbody);
  scroller.append(table);
  card.append(scroller);
  return card;
}

function renderCharterChipEditor(options: {
  idPrefix: string;
  label: string;
  placeholder: string;
  emptyText: string;
  values: readonly string[];
  suggestions?: readonly string[];
  disabled: boolean;
  normalize?: (value: string) => string;
  onChange: (nextValues: string[]) => void;
}): HTMLElement {
  const box = el('div', 'ac-chip-editor');
  box.dataset.charterChipEditor = options.idPrefix;
  box.append(el('span', 'ac-section-label', options.label));

  const list = el('div', 'ac-chip-list');
  if (!options.values.length) {
    list.append(el('span', 'ac-card__desc', options.emptyText));
  } else {
    for (const item of options.values) {
      const chip = el('span', 'ac-chip');
      chip.append(el('span', '', item));
      const rm = el('button', 'ac-chip__remove', '×');
      rm.type = 'button';
      rm.disabled = options.disabled;
      rm.setAttribute('aria-label', t('settings.access.removeChipAria', { item }));
      rm.dataset.removeChip = item;
      rm.addEventListener('click', () => {
        options.onChange(options.values.filter((v) => v !== item));
      });
      chip.append(rm);
      list.append(chip);
    }
  }
  box.append(list);

  const inputRow = el('div', 'ac-input-row');
  const input = el('input');
  input.type = 'text';
  input.id = `${options.idPrefix}Input`;
  input.placeholder = options.placeholder;
  input.disabled = options.disabled;

  const commitAdd = () => {
    const raw = input.value;
    const normalized = options.normalize ? options.normalize(raw) : raw.trim();
    if (!normalized) return;
    if (options.values.includes(normalized)) {
      input.value = '';
      return;
    }
    input.value = '';
    options.onChange([...options.values, normalized]);
  };

  input.addEventListener('keydown', (event) => {
    if (event.key === 'Enter') {
      event.preventDefault();
      commitAdd();
    }
  });
  const addBtn = createButton({
    label: t('settings.access.addChip'),
    variant: 'secondary',
    size: 'sm',
    disabled: options.disabled,
    onClick: commitAdd,
  });
  addBtn.id = `${options.idPrefix}AddBtn`;
  inputRow.append(input, addBtn);
  box.append(inputRow);

  const unusedSuggestions = (options.suggestions ?? []).filter((s) => s && !options.values.includes(s));
  if (unusedSuggestions.length) {
    const suggestRow = el('div', 'ac-suggest-row');
    for (const suggestion of unusedSuggestions) {
      const btn = el('button', 'ac-pill-toggle', `+ ${suggestion}`);
      btn.type = 'button';
      btn.disabled = options.disabled;
      btn.dataset.suggestChip = suggestion;
      btn.addEventListener('click', () => {
        if (!options.values.includes(suggestion)) {
          options.onChange([...options.values, suggestion]);
        }
      });
      suggestRow.append(btn);
    }
    box.append(suggestRow);
  }

  return box;
}

function renderCharterCard(store: DevicesStore): HTMLElement {
  const card = el('section', 'ac-card');
  card.id = 'accessCharterCard';
  const head = el('div', 'ac-card__head');
  const titleWrap = el('div');
  titleWrap.append(
    el('h4', 'ac-card__title', t('settings.access.charterTitle')),
    el('p', 'ac-card__desc', t('settings.access.charterDesc')),
  );
  head.append(titleWrap);
  if (state.charter) {
    head.append(el(
      'span',
      'ac-badge ac-badge--accent',
      state.charterInherited
        ? t('settings.access.charterInheritedBadge')
        : t('settings.access.charterGlobalBadge'),
    ));
  }
  card.append(head);

  if (state.charterUnavailable || !state.charter) {
    card.append(el('div', 'ac-empty', t('settings.access.charterUnavailable')));
    return card;
  }

  const charter = state.charter;
  const disabled = state.savingCharter || !store.client.saveResourceCharter;

  // Strategy selector
  const strategyRow = el('div', 'ac-charter-row');
  strategyRow.append(el('span', 'ac-section-label', t('devicesPage.hub.strategyLabel')));
  const strategyPills = el('div', 'ac-pill-group');
  for (const item of STRATEGIES) {
    const active = charter.strategy === item.id;
    const btn = el('button', `ac-pill-toggle${active ? ' is-active' : ''}`, t(item.labelKey));
    btn.type = 'button';
    btn.disabled = disabled;
    btn.dataset.charterStrategy = item.id;
    btn.setAttribute('aria-pressed', active ? 'true' : 'false');
    btn.addEventListener('click', () => {
      if (charter.strategy === item.id) return;
      void saveCharterPatch(store, { strategy: item.id });
    });
    strategyPills.append(btn);
  }
  strategyRow.append(strategyPills);
  card.append(strategyRow);

  // Worker boolean grants
  const grantsRow = el('div', 'ac-charter-row');
  grantsRow.append(el('span', 'ac-section-label', t('devicesPage.hub.workerGrantsLabel')));
  const grantsPills = el('div', 'ac-pill-group');
  const toggles: Array<{
    key: string;
    label: string;
    active: boolean;
    patch: ResourceCharterPatchPayload;
  }> = [
    {
      key: 'free_workers',
      label: t('devicesPage.hub.grantFreeWorkers'),
      active: Boolean(charter.allow_free_external_workers),
      patch: { allow_free_external_workers: !charter.allow_free_external_workers },
    },
    {
      key: 'auto_failover',
      label: t('devicesPage.hub.grantAutoFailover'),
      active: Boolean(charter.auto_fallback_on_free_failure),
      patch: { auto_fallback_on_free_failure: !charter.auto_fallback_on_free_failure },
    },
    {
      key: 'compute',
      label: t('devicesPage.hub.grantCompute'),
      active: Boolean(charter.worker_grants.compute),
      patch: { worker_grants: { ...charter.worker_grants, compute: !charter.worker_grants.compute } },
    },
    {
      key: 'storage',
      label: t('devicesPage.hub.grantStorage'),
      active: Boolean(charter.worker_grants.storage),
      patch: { worker_grants: { ...charter.worker_grants, storage: !charter.worker_grants.storage } },
    },
    {
      key: 'network',
      label: t('devicesPage.hub.grantNetwork'),
      active: Boolean(charter.worker_grants.network),
      patch: { worker_grants: { ...charter.worker_grants, network: !charter.worker_grants.network } },
    },
    {
      key: 'isolated_browser',
      label: t('devicesPage.hub.grantIsolatedBrowser'),
      active: Boolean(charter.worker_grants.isolated_browser),
      patch: {
        worker_grants: {
          ...charter.worker_grants,
          isolated_browser: !charter.worker_grants.isolated_browser,
        },
      },
    },
  ];
  for (const toggle of toggles) {
    const btn = el('button', `ac-pill-toggle${toggle.active ? ' is-active' : ''}`, toggle.label);
    btn.type = 'button';
    btn.disabled = disabled;
    btn.dataset.charterToggle = toggle.key;
    btn.setAttribute('aria-pressed', toggle.active ? 'true' : 'false');
    btn.addEventListener('click', () => void saveCharterPatch(store, toggle.patch));
    grantsPills.append(btn);
  }
  grantsRow.append(grantsPills);
  card.append(grantsRow);

  // Interactive chip editors for desktop_nodes and personal_browser_domains
  const knownNodeIds = (state.devices?.fleet?.rows ?? [])
    .filter((row) => (row.kind === 'computer' || row.kind === 'server') && row.nodeId)
    .map((row) => row.nodeId as string);

  const chipGrid = el('div', 'ac-split-grid');
  chipGrid.append(
    renderCharterChipEditor({
      idPrefix: 'accessCharterDesktopNodes',
      label: t('settings.access.desktopNodesLabel'),
      placeholder: t('settings.access.desktopNodesPlaceholder'),
      emptyText: t('settings.access.desktopNodesEmpty'),
      values: charter.worker_grants.desktop_nodes ?? [],
      suggestions: knownNodeIds,
      disabled,
      onChange: (desktop_nodes) => void saveCharterPatch(store, {
        worker_grants: { ...charter.worker_grants, desktop_nodes },
      }),
    }),
    renderCharterChipEditor({
      idPrefix: 'accessCharterBrowserDomains',
      label: t('settings.access.browserDomainsLabel'),
      placeholder: t('settings.access.browserDomainsPlaceholder'),
      emptyText: t('settings.access.browserDomainsEmpty'),
      values: charter.worker_grants.personal_browser_domains ?? [],
      disabled,
      normalize: normalizeDomainChip,
      onChange: (personal_browser_domains) => void saveCharterPatch(store, {
        worker_grants: { ...charter.worker_grants, personal_browser_domains },
      }),
    }),
  );
  card.append(chipGrid);
  return card;
}

function renderBoundariesCard(): HTMLElement {
  const card = el('section', 'ac-card');
  card.id = 'accessBoundariesCard';
  const head = el('div', 'ac-card__head');
  const titleWrap = el('div');
  titleWrap.append(
    el('h4', 'ac-card__title', t('settings.access.boundariesTitle')),
    el('p', 'ac-card__desc', t('settings.access.boundariesDesc')),
  );
  const headActions = el('div', 'ac-card__meta');
  headActions.append(
    createButton({
      label: t('settings.access.openSearchBoundaries'),
      variant: 'ghost',
      size: 'sm',
      onClick: () => jumpTab('search'),
    }),
    createButton({
      label: t('settings.desktopHub'),
      variant: 'ghost',
      size: 'sm',
      onClick: () => openResourcesWorkspace(),
    }),
  );
  head.append(titleWrap, headActions);
  card.append(head);

  // Browser status strip
  const statusStrip = el('div', 'ac-card__meta');
  const bStatus = state.browserStatus;
  if (bStatus?.connected) {
    const client = bStatus.clients?.[0];
    statusStrip.append(
      el(
        'span',
        'ac-badge ac-badge--ok',
        t('settings.browserConnectedTpl', {
          name: client?.profile || client?.name || client?.client_id || t('settings.browserConnection'),
        }),
      ),
      el(
        'span',
        'ac-badge',
        t('settings.browserProtocolTpl', {
          version: String(client?.protocol_version ?? bStatus.clientProtocolVersion ?? 1),
        }),
      ),
    );
    const caps = new Set((client?.capabilities ?? bStatus.capabilities ?? []).map(String));
    if (caps.has('devtools_console') && caps.has('js_debugger')) {
      statusStrip.append(el('span', 'ac-badge ac-badge--ok', t('settings.browserDevtoolsReady')));
    }
  } else {
    statusStrip.append(el('span', 'ac-badge', t('settings.browserOffline')));
  }
  if (state.browserAdapters) {
    statusStrip.append(el(
      'span',
      'ac-badge',
      t('settings.browserAdapterSummaryTpl', {
        available: Number(state.browserAdapters.available_count ?? 0),
        total: Number(state.browserAdapters.count ?? 0),
      }),
    ));
  }
  card.append(statusStrip);

  const grid = el('div', 'ac-split-grid');

  // 1. Browser Read-Denied Domains & Write Grants
  const browserSub = el('div', 'ac-subcard');
  browserSub.append(el('h5', 'ac-subcard__title', t('settings.access.browserDeniedTitle')));
  const denyRow = el('div', 'ac-input-row');
  const denyInput = el('input');
  denyInput.type = 'text';
  denyInput.id = 'accessBrowserDenyInput';
  denyInput.placeholder = t('settings.access.browserDenyPlaceholder');
  denyInput.disabled = state.browserBusy;
  const submitDeny = () => {
    const domain = normalizeDomainChip(denyInput.value);
    if (!domain) return;
    const current = state.browserAccess?.read_denied_domains ?? [];
    if (current.includes(domain)) {
      denyInput.value = '';
      return;
    }
    denyInput.value = '';
    void mutateBrowserAccess({ read_denied_domains: [...current, domain] });
  };
  denyInput.addEventListener('keydown', (event) => {
    if (event.key === 'Enter') {
      event.preventDefault();
      submitDeny();
    }
  });
  const denyBtn = createButton({
    label: t('settings.access.browserDenyBtn'),
    variant: 'secondary',
    size: 'sm',
    disabled: state.browserBusy,
    onClick: submitDeny,
  });
  denyBtn.id = 'accessBrowserDenyBtn';
  denyRow.append(denyInput, denyBtn);
  browserSub.append(denyRow);

  const deniedDomains = state.browserAccess?.read_denied_domains ?? [];
  if (!deniedDomains.length) {
    browserSub.append(el('p', 'ac-card__desc', t('settings.access.browserDeniedEmpty')));
  } else {
    const list = el('div', 'ac-row-list');
    for (const domain of deniedDomains) {
      const item = el('div', 'ac-list-item');
      item.append(el('span', 'ac-list-item__main', domain));
      item.append(createButton({
        label: t('settings.browserRestore'),
        variant: 'ghost',
        size: 'sm',
        disabled: state.browserBusy,
        onClick: () => void mutateBrowserAccess({
          read_denied_domains: deniedDomains.filter((d) => d !== domain),
        }),
      }));
      list.append(item);
    }
    browserSub.append(list);
  }

  browserSub.append(el('h5', 'ac-subcard__title', t('settings.access.browserWritesTitle')));
  const writeGrants = state.browserAccess?.write_grants ?? [];
  if (!writeGrants.length) {
    browserSub.append(el('p', 'ac-card__desc', t('settings.access.browserWritesEmpty')));
  } else {
    const list = el('div', 'ac-row-list');
    for (const grant of writeGrants) {
      const domain = String(grant.domain ?? '');
      const clientId = String(grant.client_id ?? '');
      const profile = String(grant.profile ?? '');
      const item = el('div', 'ac-list-item');
      const copy = el('div', 'ac-list-item__copy');
      copy.append(
        el('span', 'ac-list-item__main', domain),
        el('span', 'ac-list-item__sub', t('settings.browserWriteGrantTpl', { browser: profile || clientId })),
      );
      item.append(copy, createButton({
        label: t('settings.browserRevoke'),
        variant: 'danger',
        size: 'sm',
        disabled: state.browserBusy,
        onClick: () => void mutateBrowserAccess({
          revoke: { domain, client_id: clientId, profile },
        }),
      }));
      list.append(item);
    }
    browserSub.append(list);
  }
  grid.append(browserSub);

  // 2. Fabric network_exports & delegated_public_web
  const fabricSub = el('div', 'ac-subcard');
  fabricSub.append(el('h5', 'ac-subcard__title', t('settings.access.fabricTitle')));
  const fabricSrc = state.devices?.sources?.fabric;
  const center = fabricSrc?.state === 'ok' ? fabricSrc.value.resource_center : null;
  const exportsList = center?.network_exports ?? [];
  const delegatedWeb = center?.delegated_public_web ?? [];
  if (!exportsList.length && !delegatedWeb.length) {
    fabricSub.append(el('p', 'ac-card__desc', t('settings.access.fabricEmpty')));
  } else {
    const list = el('div', 'ac-row-list');
    for (const exp of exportsList) {
      const item = el('div', 'ac-list-item');
      const copy = el('div', 'ac-list-item__copy');
      copy.append(
        el('span', 'ac-list-item__main', exp.target),
        el('span', 'ac-list-item__sub', `${exp.provider_node_id} · ${exp.bridge_kind}`),
      );
      item.append(
        copy,
        el(
          'span',
          `ac-badge ${exp.authorized ? 'ac-badge--ok' : 'ac-badge--warn'}`,
          exp.authorized ? t('settings.access.fabricAuthorized') : t('settings.access.fabricPending'),
        ),
      );
      list.append(item);
    }
    for (const share of delegatedWeb) {
      const item = el('div', 'ac-list-item');
      const copy = el('div', 'ac-list-item__copy');
      copy.append(el('span', 'ac-list-item__main', share.target));
      item.append(
        copy,
        el(
          'span',
          `ac-badge ${share.paired_nodes ? 'ac-badge--accent' : ''}`,
          share.paired_nodes ? t('settings.access.fabricPairedNodes') : t('settings.access.fabricHomeOnly'),
        ),
      );
      list.append(item);
    }
    fabricSub.append(list);
  }
  grid.append(fabricSub);

  card.append(grid);
  return card;
}

function renderPostureCard(): HTMLElement {
  const card = el('section', 'ac-card');
  card.id = 'accessPostureCard';
  const head = el('div', 'ac-card__head');
  const titleWrap = el('div');
  titleWrap.append(
    el('h4', 'ac-card__title', t('settings.access.postureTitle')),
    el('p', 'ac-card__desc', t('settings.access.postureDesc')),
  );
  head.append(titleWrap);
  card.append(head);

  const stats = el('div', 'ac-posture-stats');

  // OS Sandbox posture (gracefully omitted on older servers without `sandbox`)
  const sandbox = state.serverConfig?.sandbox;
  if (sandbox && typeof sandbox === 'object') {
    const tile = el('div', 'ac-stat-tile');
    tile.dataset.postureSandbox = 'true';
    tile.append(el('span', 'ac-stat-tile__label', t('settings.access.sandboxLabel')));
    const summary = [sandbox.mode, sandbox.mechanism].filter(Boolean).join(' · ') || '—';
    tile.append(el('strong', 'ac-stat-tile__value', summary));
    const sandboxEnabled = typeof sandbox.active === 'boolean'
      ? sandbox.active
      : typeof sandbox.available === 'boolean'
        ? sandbox.available
        : undefined;
    if (typeof sandboxEnabled === 'boolean') {
      tile.append(el(
        'span',
        `ac-badge ${sandboxEnabled ? 'ac-badge--ok' : ''}`,
        sandboxEnabled ? t('settings.access.sandboxActive') : t('settings.access.sandboxInactive'),
      ));
    }
    stats.append(tile);
  }

  // Tool Registry counts
  const counts = computeToolCounts(state.toolsInventory);
  for (const [label, value] of [
    [t('settings.access.toolsTotalLabel'), String(counts.total)],
    [t('settings.access.toolsWriteLabel'), String(counts.writeGated)],
    [t('settings.access.toolsMcpLabel'), String(counts.mcp)],
  ] as const) {
    const tile = el('div', 'ac-stat-tile');
    tile.append(
      el('span', 'ac-stat-tile__label', label),
      el('strong', 'ac-stat-tile__value', value),
    );
    stats.append(tile);
  }
  card.append(stats);

  // Per-conversation Desktop Control readiness indicator
  const guiNodes = (state.devices?.fleet?.rows ?? []).filter((row) => {
    if (row.kind !== 'computer' || row.state !== 'online') return false;
    return row.permissions ? row.permissions.effective.gui === true : row.declared.gui === true;
  });
  const guiBox = el('div', 'ac-list-item');
  guiBox.dataset.desktopGuiReady = guiNodes.length > 0 ? 'true' : 'false';
  const guiCopy = el('div', 'ac-list-item__copy');
  guiCopy.append(
    el('span', 'ac-section-label', t('settings.access.desktopGuiLabel')),
    el(
      'span',
      'ac-list-item__sub',
      guiNodes.length > 0
        ? t('settings.access.desktopGuiReady', { nodes: guiNodes.map(deviceDisplayName).join(', ') })
        : t('settings.access.desktopGuiNotReady'),
    ),
  );
  guiBox.append(
    guiCopy,
    el(
      'span',
      `ac-badge ${guiNodes.length > 0 ? 'ac-badge--ok' : 'ac-badge--warn'}`,
      guiNodes.length > 0 ? t('devicesPage.drawer.effOn') : t('devicesPage.drawer.deviceOffShort'),
    ),
  );
  card.append(guiBox);

  // 1-click governance jumps
  const jumps = el('div', 'ac-links-bar');
  for (const [key, label] of [
    ['tools', t('settings.access.jumpTools')],
    ['mcp', t('settings.access.jumpMcp')],
    ['preferences', t('settings.access.jumpDelegation')],
    ['messaging', t('settings.access.jumpMessaging')],
  ] as const) {
    jumps.append(createButton({
      label,
      variant: 'secondary',
      size: 'sm',
      onClick: () => jumpTab(key),
    }));
  }
  card.append(jumps);
  return card;
}

function renderTokensCard(): HTMLElement {
  const card = el('section', 'ac-card');
  card.id = 'accessTokensCard';
  const head = el('div', 'ac-card__head');
  const titleWrap = el('div');
  titleWrap.append(
    el('h4', 'ac-card__title', t('settings.access.tokensTitle')),
    el('p', 'ac-card__desc', t('settings.access.tokensDesc')),
  );
  head.append(titleWrap);
  card.append(head);

  if (!state.keys.length) {
    card.append(el('div', 'ac-empty', t('settings.access.tokensEmpty')));
  } else {
    const scroller = el('div', 'ac-matrix-scroll');
    const table = el('table', 'ac-tokens-table');
    const thead = el('thead');
    const hRow = el('tr');
    for (const col of [
      t('settings.access.colTokenName'),
      t('settings.access.colTokenPrefix'),
      t('settings.access.colTokenScopes'),
      t('settings.access.colTokenCreated'),
      t('settings.access.colTokenExpires'),
      t('settings.access.colTokenLastUsed'),
      t('settings.access.colTokenStatus'),
      '',
    ]) {
      const th = el('th', '', col);
      th.scope = 'col';
      hRow.append(th);
    }
    thead.append(hRow);

    const tbody = el('tbody');
    for (const key of state.keys) {
      const tr = el('tr');
      tr.dataset.tokenId = key.id;
      tr.append(
        el('td', '', key.name),
        el('td', '', key.prefix ? `${key.prefix}…` : '—'),
      );
      const scopesTd = el('td');
      const scopesWrap = el('div', 'ac-token-scopes');
      for (const scope of key.scopes ?? []) {
        scopesWrap.append(el('span', 'ac-badge', scope));
      }
      scopesTd.append(scopesWrap);
      tr.append(
        scopesTd,
        el('td', '', formatEpoch(key.created_at)),
        el('td', '', formatEpoch(key.expires_at, t('settings.access.tokenNeverExpires'))),
        el('td', '', formatEpoch(key.last_used_at)),
      );
      const statusTd = el('td');
      statusTd.append(el(
        'span',
        `ac-badge ${key.disabled ? 'ac-badge--warn' : 'ac-badge--ok'}`,
        key.disabled ? t('settings.access.tokenDisabled') : t('settings.access.tokenActive'),
      ));
      const actionTd = el('td');
      const revokeBtn = createButton({
        label: t('settings.integrations.revoke'),
        variant: 'danger',
        size: 'sm',
        disabled: state.revokingKeyId === key.id,
        onClick: () => void handleRevokeKey(key),
      });
      revokeBtn.dataset.revokeTokenId = key.id;
      actionTd.append(revokeBtn);
      tr.append(statusTd, actionTd);
      tbody.append(tr);
    }
    table.append(thead, tbody);
    scroller.append(table);
    card.append(scroller);
  }

  const links = el('div', 'ac-links-bar');
  links.append(
    createButton({
      label: t('settings.access.jumpVault'),
      variant: 'ghost',
      size: 'sm',
      onClick: () => jumpTab('advanced'),
    }),
    createButton({
      label: t('settings.access.jumpHubCreds'),
      variant: 'ghost',
      size: 'sm',
      onClick: () => openResourcesWorkspace(),
    }),
    createButton({
      label: t('settings.access.jumpEdition'),
      variant: 'ghost',
      size: 'sm',
      onClick: () => jumpTab('edition'),
    }),
  );
  card.append(links);
  return card;
}

function render(doc: Document = activeDoc): void {
  const root = doc.getElementById('accessCenterRoot');
  if (!root) return;
  const store = getDevicesStore();
  root.replaceChildren(
    renderHero(store),
    renderFleetMatrixCard(store),
    renderCharterCard(store),
    renderBoundariesCard(),
    renderPostureCard(),
    renderTokensCard(),
  );
}

async function refreshAuxiliaryData(store: DevicesStore): Promise<void> {
  const currentGen = generation;
  abortController?.abort();
  abortController = new AbortController();
  const signal = abortController.signal;

  const rt = runtime();
  state.loadingAux = true;
  const [charterRes, browserRes, cfgRes, toolsRes, keysRes] = await Promise.allSettled([
    store.client.getResourceCharter
      ? store.client.getResourceCharter(undefined, signal)
      : Promise.resolve(null),
    reloadBrowserBoundaries(currentGen),
    rt.Api?.serverConfig?.get
      ? rt.Api.serverConfig.get({ signal })
      : Promise.resolve(rt._serverConfig ?? null),
    rt.Api?.tools?.inventory
      ? rt.Api.tools.inventory({ signal })
      : Promise.resolve(null),
    rt.Api?.keys?.list
      ? rt.Api.keys.list()
      : Promise.resolve({ keys: [] }),
  ]);

  if (currentGen !== generation || signal.aborted) return;
  state.loadingAux = false;

  if (charterRes.status === 'fulfilled' && charterRes.value?.charter) {
    state.charter = charterRes.value.charter;
    state.charterInherited = Boolean(charterRes.value.inherited_from_global);
    state.charterUnavailable = false;
  } else {
    const hubCharter = state.devices?.sources?.hub?.state === 'ok'
      ? state.devices.sources.hub.value.charter ?? null
      : null;
    if (hubCharter) {
      state.charter = hubCharter;
      state.charterUnavailable = false;
    } else if (!state.charter) {
      state.charterUnavailable = true;
    }
  }
  void browserRes;
  if (cfgRes.status === 'fulfilled' && cfgRes.value) {
    state.serverConfig = cfgRes.value;
  } else if (rt._serverConfig) {
    state.serverConfig = rt._serverConfig;
  }
  state.toolsInventory = toolsRes.status === 'fulfilled' ? (toolsRes.value ?? null) : null;
  state.keys = keysRes.status === 'fulfilled' && Array.isArray(keysRes.value?.keys)
    ? keysRes.value.keys
    : [];

  render(activeDoc);
}

export async function populateAccessTab(doc: Document = document): Promise<void> {
  const root = doc.getElementById('accessCenterRoot');
  if (!root) return;
  activeDoc = doc;
  generation += 1;

  const store = getDevicesStore();
  unsubscribeStore?.();
  state.devices = store.snapshot();
  unsubscribeStore = store.subscribe((snapshot) => {
    state.devices = snapshot;
    if (!state.charter && snapshot.sources?.hub?.state === 'ok' && snapshot.sources.hub.value.charter) {
      state.charter = snapshot.sources.hub.value.charter;
      state.charterUnavailable = false;
    }
    render(doc);
  });

  if (!languageListener) {
    languageListener = () => render(activeDoc);
    window.addEventListener('tofu:language-change', languageListener);
  }

  render(doc);
  await refreshAuxiliaryData(store);
}

export function destroyAccessTab(): void {
  generation += 1;
  abortController?.abort();
  abortController = null;
  unsubscribeStore?.();
  unsubscribeStore = null;
  if (languageListener) {
    window.removeEventListener('tofu:language-change', languageListener);
    languageListener = null;
  }
  closeDrawer?.();
  closeDrawer = null;
}

export function resetAccessCenterForTests(): void {
  destroyAccessTab();
  state = initialState();
}
