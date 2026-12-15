/**
 * Developer & Ecosystem Integrations panel (`#settingsTab_integrations`), hosted as a
 * segmented sub-tab under Settings → Extensions (keeping the 8 primary rail tabs intact).
 *
 * Covers two self-service surfaces:
 * 1. **ToFu MCP Server Setup Wizard (`/mcp`)**: live Remote Access / local URL,
 *    6-domain profile selector, one-click scoped PAT generation (`POST /api/v4/keys`
 *    with `mcp:serve` + optional `mcp:<domain>` / `chat`), key list + revoke, and
 *    copyable setup snippets for Claude Code, Cursor, and Codex.
 * 2. **Signed Outbound Webhooks Console (`/api/v4/webhooks`)**: endpoint CRUD,
 *    event subscription picker, one-time HMAC signing secret display & rotation,
 *    one-click test event delivery, and delivery receipts viewer.
 */
import './developer-integrations.css';
import { featureRegistry } from '../../feature-registry';
import { t, type I18nKey } from '../../i18n';
import { createButton, createSpinner, toast } from '../../ui';
import type { ApiKeyRow, KeysEndpoints } from '../../api/endpoint-registry/keys';
import type {
  WebhookDeliveryReceipt,
  WebhookSubscription,
  WebhooksEndpoints,
} from '../../api/endpoint-registry/webhooks';
import { isValidHubSnapshot } from '../devices/hub-model';
import type { DevicesSnapshot } from '../devices/live';
import { getDevicesStore } from '../devices/shell';

export type McpClientKind = 'claude-code' | 'cursor' | 'codex';

export const MCP_PROFILES = ['memory', 'knowledge', 'research', 'conv', 'office', 'search'] as const;
export type McpProfileName = (typeof MCP_PROFILES)[number];

export const WEBHOOK_EVENT_PRESETS = [
  'deliverable.completed',
  'deliverable.failed',
  'media_generation.settled',
  'conversation.done',
  'webhook.test',
] as const;

interface PanelState {
  loading: boolean;
  error: string | null;
  remoteActive: boolean;
  remoteUrl: string;
  selectedProfiles: Set<McpProfileName>;
  includeChatScope: boolean;
  activeClient: McpClientKind;
  patName: string;
  patCreating: boolean;
  revealedToken: string | null;
  keys: ApiKeyRow[];
  webhooks: WebhookSubscription[];
  webhookUrl: string;
  webhookChannel: string;
  webhookEvents: Set<string>;
  webhookCreating: boolean;
  revealedWebhookSecret: { subId: string; secret: string } | null;
  deliveriesBySub: Map<string, WebhookDeliveryReceipt[]>;
  expandedDeliveries: Set<string>;
  testingSubId: string | null;
}

let state: PanelState = createInitialState();
let unsubscribeStore: (() => void) | null = null;
let languageListener: (() => void) | null = null;
let generation = 0;

function createInitialState(): PanelState {
  return {
    loading: false,
    error: null,
    remoteActive: false,
    remoteUrl: '',
    selectedProfiles: new Set<McpProfileName>(),
    includeChatScope: true,
    activeClient: 'claude-code',
    patName: 'IDE MCP Client',
    patCreating: false,
    revealedToken: null,
    keys: [],
    webhooks: [],
    webhookUrl: '',
    webhookChannel: '',
    webhookEvents: new Set<string>(['deliverable.completed', 'media_generation.settled']),
    webhookCreating: false,
    revealedWebhookSecret: null,
    deliveriesBySub: new Map(),
    expandedDeliveries: new Set(),
    testingSubId: null,
  };
}

function keysApi(): KeysEndpoints | undefined {
  return (featureRegistry.Api as { keys?: KeysEndpoints } | undefined)?.keys;
}

function webhooksApi(): WebhooksEndpoints | undefined {
  return (featureRegistry.Api as { webhooks?: WebhooksEndpoints } | undefined)?.webhooks;
}

function openRemoteAccessConsole(): void {
  const fn = featureRegistry.openRemoteAccess;
  if (typeof fn === 'function') (fn as () => void)();
}

function confirmAction(message: string, danger = false): Promise<boolean> {
  const fn = featureRegistry.showConfirm as
    | ((msg: string, opts?: { danger?: boolean }) => Promise<boolean>)
    | undefined;
  if (typeof fn === 'function') return fn(message, { danger });
  return Promise.resolve(true);
}

async function copyWithToast(text: string): Promise<void> {
  try {
    if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      toast(t('settings.integrations.copied'), { variant: 'success' });
      return;
    }
  } catch {
    // Fallback notification below.
  }
  toast(text, { variant: 'info' });
}

export function resolvePublicBaseUrl(remoteActive: boolean, remoteUrl: string, origin?: string): string {
  const cleanRemote = remoteActive ? remoteUrl.trim().replace(/\/+$/, '') : '';
  if (cleanRemote) return cleanRemote;
  const fallback = (origin ?? (typeof window !== 'undefined' ? window.location.origin : 'http://127.0.0.1:15000'))
    .trim()
    .replace(/\/+$/, '');
  return fallback || 'http://127.0.0.1:15000';
}

export function buildMcpEndpointUrl(baseUrl: string, profiles: ReadonlySet<McpProfileName>): string {
  const cleanBase = baseUrl.replace(/\/+$/, '');
  if (!profiles.size || profiles.size === MCP_PROFILES.length) {
    return `${cleanBase}/mcp`;
  }
  const ordered = MCP_PROFILES.filter((p) => profiles.has(p));
  return `${cleanBase}/mcp?profile=${ordered.join(',')}`;
}

export function buildMcpPatScopes(
  profiles: ReadonlySet<McpProfileName>,
  includeChatScope: boolean,
): string[] {
  const scopes = ['mcp:serve'];
  if (profiles.size > 0 && profiles.size < MCP_PROFILES.length) {
    for (const p of MCP_PROFILES) {
      if (profiles.has(p)) scopes.push(`mcp:${p}`);
    }
  }
  if (includeChatScope) scopes.push('chat');
  return scopes;
}

export function buildMcpClientSnippet(
  client: McpClientKind,
  endpointUrl: string,
  token: string | null,
): string {
  const bearer = token?.trim() || '<YOUR_TOFU_PAT>';
  if (client === 'claude-code') {
    return [
      `# CLI one-liner`,
      `claude mcp add --transport http tofu "${endpointUrl}" \\`,
      `  --header "Authorization: Bearer ${bearer}"`,
      ``,
      `# Or add to .mcp.json`,
      JSON.stringify({
        mcpServers: {
          tofu: {
            type: 'http',
            url: endpointUrl,
            headers: {
              Authorization: `Bearer ${bearer}`,
            },
          },
        },
      }, null, 2),
    ].join('\n');
  }
  if (client === 'cursor') {
    return JSON.stringify({
      mcpServers: {
        tofu: {
          url: endpointUrl,
          headers: {
            Authorization: `Bearer ${bearer}`,
          },
        },
      },
    }, null, 2);
  }
  // Codex (~/.codex/config.toml)
  return [
    `# ~/.codex/config.toml`,
    `[mcp_servers.tofu]`,
    `url = "${endpointUrl}"`,
    `bearer_token_env_var = "TOFU_API_TOKEN"`,
    ``,
    `# Shell export (one-time)`,
    `export TOFU_API_TOKEN="${bearer}"`,
  ].join('\n');
}

function readRemoteAccessFromSnapshot(snapshot: DevicesSnapshot): { active: boolean; url: string } {
  const rawHub = snapshot.sources?.hub?.state === 'ok' ? snapshot.sources.hub.value : null;
  const serverHub = isValidHubSnapshot(rawHub) ? rawHub : null;
  return {
    active: Boolean(serverHub?.summary.highlights.remote_access_active),
    url: serverHub?.summary.highlights.remote_access_url?.trim() || '',
  };
}

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className?: string,
  text?: string,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (typeof text === 'string') node.textContent = text;
  return node;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function formatTs(epochSeconds: number | null | undefined): string {
  if (!epochSeconds || !Number.isFinite(epochSeconds)) return '—';
  const ms = epochSeconds > 1e12 ? epochSeconds : epochSeconds * 1000;
  try {
    return new Date(ms).toLocaleString();
  } catch {
    return String(epochSeconds);
  }
}

async function handleGeneratePat(): Promise<void> {
  const api = keysApi();
  if (!api) return;
  const name = state.patName.trim() || 'IDE MCP Client';
  const scopes = buildMcpPatScopes(state.selectedProfiles, state.includeChatScope);
  state.patCreating = true;
  renderPanel();
  try {
    const res = await api.create({ name, scopes });
    if (res?.token) {
      state.revealedToken = res.token;
    }
    if (res?.key) {
      state.keys = [res.key, ...state.keys.filter((k) => k.id !== res.key.id)];
    }
    toast(t('settings.integrations.patCreated'), { variant: 'success' });
  } catch (err) {
    toast(t('settings.integrations.actionFailed', { error: errorMessage(err) }), { variant: 'error' });
  } finally {
    state.patCreating = false;
    renderPanel();
  }
}

async function handleRevokePat(key: ApiKeyRow): Promise<void> {
  const api = keysApi();
  if (!api) return;
  const ok = await confirmAction(t('settings.integrations.patRevokeConfirm', { name: key.name }), true);
  if (!ok) return;
  try {
    await api.revoke(key.id);
    state.keys = state.keys.filter((item) => item.id !== key.id);
    toast(t('settings.integrations.patRevoked'), { variant: 'success' });
    renderPanel();
  } catch (err) {
    toast(t('settings.integrations.actionFailed', { error: errorMessage(err) }), { variant: 'error' });
  }
}

async function handleCreateWebhook(): Promise<void> {
  const api = webhooksApi();
  if (!api) return;
  const url = state.webhookUrl.trim();
  if (!url) {
    toast(t('settings.integrations.webhookUrlRequired'), { variant: 'warning' });
    return;
  }
  state.webhookCreating = true;
  renderPanel();
  try {
    const res = await api.create({
      url,
      channel: state.webhookChannel.trim() || undefined,
      event_types: [...state.webhookEvents],
    });
    if (res?.subscription) {
      const sub = res.subscription;
      state.webhooks = [sub, ...state.webhooks.filter((w) => w.id !== sub.id)];
      if (sub.secret) {
        state.revealedWebhookSecret = { subId: sub.id, secret: sub.secret };
      }
      state.webhookUrl = '';
      state.webhookChannel = '';
    }
    toast(t('settings.integrations.webhookCreated'), { variant: 'success' });
  } catch (err) {
    toast(t('settings.integrations.actionFailed', { error: errorMessage(err) }), { variant: 'error' });
  } finally {
    state.webhookCreating = false;
    renderPanel();
  }
}

async function handleToggleWebhook(sub: WebhookSubscription): Promise<void> {
  const api = webhooksApi();
  if (!api) return;
  try {
    const res = await api.update(sub.id, { disabled: !sub.disabled });
    if (res?.subscription) {
      state.webhooks = state.webhooks.map((w) => (w.id === sub.id ? res.subscription : w));
    }
    renderPanel();
  } catch (err) {
    toast(t('settings.integrations.actionFailed', { error: errorMessage(err) }), { variant: 'error' });
  }
}

async function handleRotateWebhookSecret(sub: WebhookSubscription): Promise<void> {
  const api = webhooksApi();
  if (!api) return;
  const ok = await confirmAction(t('settings.integrations.webhookRotateConfirm'));
  if (!ok) return;
  try {
    const res = await api.update(sub.id, { rotate_secret: true });
    if (res?.subscription?.secret) {
      state.revealedWebhookSecret = { subId: sub.id, secret: res.subscription.secret };
    }
    toast(t('settings.integrations.webhookSecretRotated'), { variant: 'success' });
    renderPanel();
  } catch (err) {
    toast(t('settings.integrations.actionFailed', { error: errorMessage(err) }), { variant: 'error' });
  }
}

async function handleDeleteWebhook(sub: WebhookSubscription): Promise<void> {
  const api = webhooksApi();
  if (!api) return;
  const ok = await confirmAction(t('settings.integrations.webhookDeleteConfirm', { url: sub.url }), true);
  if (!ok) return;
  try {
    await api.remove(sub.id);
    state.webhooks = state.webhooks.filter((w) => w.id !== sub.id);
    state.deliveriesBySub.delete(sub.id);
    state.expandedDeliveries.delete(sub.id);
    toast(t('settings.integrations.webhookDeleted'), { variant: 'success' });
    renderPanel();
  } catch (err) {
    toast(t('settings.integrations.actionFailed', { error: errorMessage(err) }), { variant: 'error' });
  }
}

async function handleTestWebhook(sub: WebhookSubscription): Promise<void> {
  const api = webhooksApi();
  if (!api) return;
  state.testingSubId = sub.id;
  renderPanel();
  try {
    const res = await api.test(sub.id);
    const receipt = res?.delivery;
    if (receipt) {
      const existing = state.deliveriesBySub.get(sub.id) || [];
      state.deliveriesBySub.set(sub.id, [receipt, ...existing.filter((d) => d.id !== receipt.id)]);
      state.expandedDeliveries.add(sub.id);
      if (receipt.ok) {
        toast(t('settings.integrations.webhookTestOk', {
          status: receipt.status_code ?? 200,
          ms: receipt.duration_ms,
        }), { variant: 'success' });
      } else {
        toast(t('settings.integrations.webhookTestFail', {
          detail: receipt.error || `HTTP ${receipt.status_code ?? 'error'}`,
        }), { variant: 'error' });
      }
    }
  } catch (err) {
    toast(t('settings.integrations.actionFailed', { error: errorMessage(err) }), { variant: 'error' });
  } finally {
    state.testingSubId = null;
    renderPanel();
  }
}

async function handleToggleDeliveries(sub: WebhookSubscription): Promise<void> {
  if (state.expandedDeliveries.has(sub.id)) {
    state.expandedDeliveries.delete(sub.id);
    renderPanel();
    return;
  }
  state.expandedDeliveries.add(sub.id);
  const api = webhooksApi();
  if (!api) {
    renderPanel();
    return;
  }
  try {
    const res = await api.deliveries(sub.id, 10);
    state.deliveriesBySub.set(sub.id, Array.isArray(res?.deliveries) ? res.deliveries : []);
  } catch (err) {
    toast(t('settings.integrations.actionFailed', { error: errorMessage(err) }), { variant: 'error' });
  }
  renderPanel();
}

function renderMcpServerCard(): HTMLElement {
  const card = el('section', 'dev-int-card');
  card.id = 'tofuMcpServerWizardCard';
  const baseUrl = resolvePublicBaseUrl(state.remoteActive, state.remoteUrl);
  const endpointUrl = buildMcpEndpointUrl(baseUrl, state.selectedProfiles);
  const gatewayUrl = `${baseUrl}/v1`;

  const head = el('div', 'dev-int-card-head');
  const titleWrap = el('div');
  titleWrap.append(
    el('h4', 'dev-int-card-title', t('settings.integrations.mcpTitle')),
    el('p', 'dev-int-card-desc', t('settings.integrations.mcpDesc')),
  );
  const pill = el(
    'span',
    `dev-int-status-pill ${state.remoteActive && state.remoteUrl ? 'is-live' : 'is-warn'}`,
    state.remoteActive && state.remoteUrl
      ? t('settings.integrations.tunnelLive')
      : t('settings.integrations.tunnelLocalOnly'),
  );
  head.append(titleWrap, pill);
  card.append(head);

  // Live MCP Endpoint URL bar
  const urlBar = el('div', 'dev-int-url-bar');
  const code = el('code', 'dev-int-url-code', endpointUrl);
  code.id = 'tofuMcpEndpointUrl';
  const copyUrlBtn = createButton({
    label: t('settings.integrations.copy'),
    variant: 'secondary',
    size: 'sm',
    onClick: () => { void copyWithToast(endpointUrl); },
  });
  const tunnelBtn = createButton({
    label: t('settings.integrations.configureTunnel'),
    variant: 'ghost',
    size: 'sm',
    onClick: openRemoteAccessConsole,
  });
  urlBar.append(code, copyUrlBtn, tunnelBtn);
  card.append(urlBar);

  // Also show OpenAI / Anthropic / Responses compatible base URL in one compact line
  const gwHint = el('p', 'dev-int-card-desc', t('settings.integrations.gatewayHint', { url: gatewayUrl }));
  card.append(gwHint);

  // Domain profile filter pills
  card.append(el('div', 'dev-int-section-label', t('settings.integrations.profileLabel')));
  const profileRow = el('div', 'dev-int-profiles');
  for (const profile of MCP_PROFILES) {
    const active = state.selectedProfiles.has(profile);
    const chip = el('button', `dev-int-chip-toggle${active ? ' active' : ''}`, profile);
    chip.type = 'button';
    chip.dataset.mcpProfile = profile;
    chip.setAttribute('aria-pressed', active ? 'true' : 'false');
    chip.addEventListener('click', () => {
      if (state.selectedProfiles.has(profile)) state.selectedProfiles.delete(profile);
      else state.selectedProfiles.add(profile);
      renderPanel();
    });
    profileRow.append(chip);
  }
  const chatScopeChip = el(
    'button',
    `dev-int-chip-toggle${state.includeChatScope ? ' active' : ''}`,
    `+ chat (/v1/*)`,
  );
  chatScopeChip.type = 'button';
  chatScopeChip.setAttribute('aria-pressed', state.includeChatScope ? 'true' : 'false');
  chatScopeChip.addEventListener('click', () => {
    state.includeChatScope = !state.includeChatScope;
    renderPanel();
  });
  profileRow.append(chatScopeChip);
  card.append(profileRow);

  // One-click PAT generator
  const patRow = el('div', 'dev-int-form-row');
  const patField = el('div', 'dev-int-field');
  const patLabel = el('label', '', t('settings.integrations.patNameLabel'));
  patLabel.htmlFor = 'devIntPatNameInput';
  const patInput = el('input', 'dev-int-input');
  patInput.id = 'devIntPatNameInput';
  patInput.type = 'text';
  patInput.value = state.patName;
  patInput.placeholder = 'Claude Code / Cursor / Codex';
  patInput.addEventListener('input', () => { state.patName = patInput.value; });
  patField.append(patLabel, patInput);

  const scopesPreview = buildMcpPatScopes(state.selectedProfiles, state.includeChatScope).join(', ');
  const genBtn = createButton({
    label: state.patCreating ? t('settings.integrations.creating') : t('settings.integrations.patGenerate'),
    variant: 'primary',
    size: 'sm',
    disabled: state.patCreating,
    onClick: () => { void handleGeneratePat(); },
  });
  genBtn.id = 'devIntGeneratePatBtn';
  genBtn.title = scopesPreview;
  patRow.append(patField, genBtn);
  card.append(patRow);

  if (state.revealedToken) {
    const banner = el('div', 'dev-int-secret-banner');
    banner.id = 'devIntRevealedPatBanner';
    const bText = el('div', '', t('settings.integrations.patRevealOnce'));
    const tokenBox = el('code', 'dev-int-secret-value', state.revealedToken);
    const bActions = el('div', 'dev-int-actions');
    bActions.append(
      createButton({
        label: t('settings.integrations.copyToken'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => { if (state.revealedToken) void copyWithToast(state.revealedToken); },
      }),
      createButton({
        label: t('settings.integrations.dismiss'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => { state.revealedToken = null; renderPanel(); },
      }),
    );
    banner.append(bText, tokenBox, bActions);
    card.append(banner);
  }

  // Client setup snippets (Claude Code / Cursor / Codex)
  const tabs = el('div', 'dev-int-client-tabs');
  tabs.setAttribute('role', 'tablist');
  const clients: Array<{ id: McpClientKind; label: string }> = [
    { id: 'claude-code', label: 'Claude Code' },
    { id: 'cursor', label: 'Cursor' },
    { id: 'codex', label: 'Codex' },
  ];
  for (const item of clients) {
    const active = state.activeClient === item.id;
    const tabBtn = el('button', `dev-int-client-tab${active ? ' active' : ''}`, item.label);
    tabBtn.type = 'button';
    tabBtn.dataset.mcpClient = item.id;
    tabBtn.setAttribute('role', 'tab');
    tabBtn.setAttribute('aria-selected', active ? 'true' : 'false');
    tabBtn.addEventListener('click', () => {
      state.activeClient = item.id;
      renderPanel();
    });
    tabs.append(tabBtn);
  }
  card.append(tabs);

  const snippetText = buildMcpClientSnippet(state.activeClient, endpointUrl, state.revealedToken);
  const codeWrap = el('div', 'dev-int-code-wrap');
  const pre = el('pre', 'dev-int-code-block', snippetText);
  pre.id = 'devIntMcpSnippet';
  const copySnippetRow = el('div', 'dev-int-actions');
  copySnippetRow.append(createButton({
    label: t('settings.integrations.copyConfig'),
    variant: 'secondary',
    size: 'sm',
    onClick: () => { void copyWithToast(snippetText); },
  }));
  codeWrap.append(pre);
  card.append(codeWrap, copySnippetRow);

  // Existing PAT keys list
  if (state.keys.length > 0) {
    card.append(el('div', 'dev-int-section-label', t('settings.integrations.patListTitle', { count: state.keys.length })));
    const keyList = el('div', 'dev-int-list');
    for (const key of state.keys) {
      const row = el('div', 'dev-int-item');
      const rHead = el('div', 'dev-int-item-head');
      rHead.append(
        el('span', 'dev-int-item-title', `${key.name}${key.prefix ? ` (${key.prefix}…)` : ''}`),
        createButton({
          label: t('settings.integrations.revoke'),
          variant: 'danger',
          size: 'sm',
          onClick: () => { void handleRevokePat(key); },
        }),
      );
      const meta = el('div', 'dev-int-item-meta');
      for (const sc of key.scopes || []) {
        meta.append(el('span', 'dev-int-tag', sc));
      }
      row.append(rHead, meta);
      keyList.append(row);
    }
    card.append(keyList);
  }

  return card;
}

function renderWebhooksCard(): HTMLElement {
  const card = el('section', 'dev-int-card');
  card.id = 'tofuSignedWebhooksCard';

  const head = el('div', 'dev-int-card-head');
  const titleWrap = el('div');
  titleWrap.append(
    el('h4', 'dev-int-card-title', t('settings.integrations.webhooksTitle')),
    el('p', 'dev-int-card-desc', t('settings.integrations.webhooksDesc')),
  );
  head.append(titleWrap, el('span', 'dev-int-status-pill', `HMAC-SHA256`));
  card.append(head);

  // Create form
  const formRow = el('div', 'dev-int-form-row');
  const urlField = el('div', 'dev-int-field');
  const urlLabel = el('label', '', t('settings.integrations.webhookUrlLabel'));
  urlLabel.htmlFor = 'devIntWebhookUrlInput';
  const urlInput = el('input', 'dev-int-input');
  urlInput.id = 'devIntWebhookUrlInput';
  urlInput.type = 'url';
  urlInput.placeholder = 'https://hooks.example.com/tofu';
  urlInput.value = state.webhookUrl;
  urlInput.addEventListener('input', () => { state.webhookUrl = urlInput.value; });
  urlField.append(urlLabel, urlInput);

  const chField = el('div', 'dev-int-field');
  const chLabel = el('label', '', t('settings.integrations.webhookChannelLabel'));
  chLabel.htmlFor = 'devIntWebhookChannelInput';
  const chInput = el('input', 'dev-int-input');
  chInput.id = 'devIntWebhookChannelInput';
  chInput.type = 'text';
  chInput.placeholder = t('settings.integrations.webhookChannelPh');
  chInput.value = state.webhookChannel;
  chInput.addEventListener('input', () => { state.webhookChannel = chInput.value; });
  chField.append(chLabel, chInput);

  const addBtn = createButton({
    label: state.webhookCreating ? t('settings.integrations.creating') : t('settings.integrations.webhookAdd'),
    variant: 'primary',
    size: 'sm',
    disabled: state.webhookCreating,
    onClick: () => { void handleCreateWebhook(); },
  });
  addBtn.id = 'devIntAddWebhookBtn';
  formRow.append(urlField, chField, addBtn);
  card.append(formRow);

  // Event subscription chips
  card.append(el('div', 'dev-int-section-label', t('settings.integrations.webhookEventsLabel')));
  const eventsRow = el('div', 'dev-int-profiles');
  for (const evName of WEBHOOK_EVENT_PRESETS) {
    const active = state.webhookEvents.has(evName);
    const chip = el('button', `dev-int-chip-toggle${active ? ' active' : ''}`, evName);
    chip.type = 'button';
    chip.dataset.webhookEvent = evName;
    chip.setAttribute('aria-pressed', active ? 'true' : 'false');
    chip.addEventListener('click', () => {
      if (state.webhookEvents.has(evName)) state.webhookEvents.delete(evName);
      else state.webhookEvents.add(evName);
      renderPanel();
    });
    eventsRow.append(chip);
  }
  card.append(eventsRow);

  if (state.revealedWebhookSecret) {
    const secretInfo = state.revealedWebhookSecret;
    const banner = el('div', 'dev-int-secret-banner');
    banner.id = 'devIntWebhookSecretBanner';
    banner.append(
      el('div', '', t('settings.integrations.webhookSecretRevealOnce')),
      el('code', 'dev-int-secret-value', secretInfo.secret),
    );
    const bActions = el('div', 'dev-int-actions');
    bActions.append(
      createButton({
        label: t('settings.integrations.copy'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => { void copyWithToast(secretInfo.secret); },
      }),
      createButton({
        label: t('settings.integrations.dismiss'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => { state.revealedWebhookSecret = null; renderPanel(); },
      }),
    );
    banner.append(bActions);
    card.append(banner);
  }

  // Subscriptions list
  if (!state.webhooks.length) {
    card.append(el('div', 'dev-int-empty', t('settings.integrations.webhookEmpty')));
  } else {
    const list = el('div', 'dev-int-list');
    for (const sub of state.webhooks) {
      const item = el('div', 'dev-int-item');
      item.dataset.webhookId = sub.id;

      const iHead = el('div', 'dev-int-item-head');
      iHead.append(
        el('span', 'dev-int-item-title', sub.url),
        el(
          'span',
          `dev-int-status-pill ${sub.disabled ? 'is-warn' : 'is-live'}`,
          sub.disabled ? t('settings.integrations.disabled') : t('settings.integrations.enabled'),
        ),
      );
      const meta = el('div', 'dev-int-item-meta');
      if (sub.channel) meta.append(el('span', 'dev-int-tag', `ch:${sub.channel}`));
      if (sub.event_types?.length) {
        for (const ev of sub.event_types) meta.append(el('span', 'dev-int-tag', ev));
      } else {
        meta.append(el('span', 'dev-int-tag', '*'));
      }

      const actions = el('div', 'dev-int-actions');
      actions.append(
        createButton({
          label: state.testingSubId === sub.id
            ? t('settings.integrations.webhookTesting')
            : t('settings.integrations.webhookSendTest'),
          variant: 'secondary',
          size: 'sm',
          disabled: state.testingSubId === sub.id,
          onClick: () => { void handleTestWebhook(sub); },
        }),
        createButton({
          label: state.expandedDeliveries.has(sub.id)
            ? t('settings.integrations.webhookHideReceipts')
            : t('settings.integrations.webhookViewReceipts'),
          variant: 'ghost',
          size: 'sm',
          onClick: () => { void handleToggleDeliveries(sub); },
        }),
        createButton({
          label: sub.disabled ? t('settings.integrations.enable') : t('settings.integrations.disable'),
          variant: 'ghost',
          size: 'sm',
          onClick: () => { void handleToggleWebhook(sub); },
        }),
        createButton({
          label: t('settings.integrations.webhookRotateSecret'),
          variant: 'ghost',
          size: 'sm',
          onClick: () => { void handleRotateWebhookSecret(sub); },
        }),
        createButton({
          label: t('settings.integrations.delete'),
          variant: 'danger',
          size: 'sm',
          onClick: () => { void handleDeleteWebhook(sub); },
        }),
      );

      item.append(iHead, meta, actions);

      if (state.expandedDeliveries.has(sub.id)) {
        const deliveries = state.deliveriesBySub.get(sub.id) || [];
        const dBox = el('div', 'dev-int-deliveries');
        if (!deliveries.length) {
          dBox.append(el('div', 'dev-int-empty', t('settings.integrations.webhookNoReceipts')));
        } else {
          for (const rec of deliveries) {
            const dRow = el('div', 'dev-int-delivery-row');
            const badge = el(
              'span',
              rec.ok ? 'dev-int-delivery-ok' : 'dev-int-delivery-err',
              rec.ok
                ? `OK ${rec.status_code ?? 200}`
                : `ERR ${rec.status_code ?? (rec.error || 'failed')}`,
            );
            const evLabel = el('span', '', `${rec.event_type}${rec.test ? ' (test)' : ''}`);
            const timing = el('span', 'dev-int-item-meta', `${rec.duration_ms}ms · ${formatTs(rec.delivered_at)}`);
            dRow.append(badge, evLabel, timing);
            dBox.append(dRow);
          }
        }
        item.append(dBox);
      }

      list.append(item);
    }
    card.append(list);
  }

  return card;
}

export function renderPanel(doc: Document = document): void {
  const root = doc.getElementById('developerIntegrationsRoot');
  if (!root) return;
  if (state.loading) {
    root.replaceChildren(createSpinner());
    return;
  }
  root.replaceChildren(renderMcpServerCard(), renderWebhooksCard());
}

export async function populateIntegrationsTab(doc: Document = document): Promise<void> {
  const root = doc.getElementById('developerIntegrationsRoot');
  if (!root) return;
  const current = ++generation;

  const store = getDevicesStore();
  const initialRemote = readRemoteAccessFromSnapshot(store.snapshot());
  state.remoteActive = initialRemote.active;
  state.remoteUrl = initialRemote.url;

  unsubscribeStore?.();
  unsubscribeStore = store.subscribe((snap) => {
    const next = readRemoteAccessFromSnapshot(snap);
    if (next.active !== state.remoteActive || next.url !== state.remoteUrl) {
      state.remoteActive = next.active;
      state.remoteUrl = next.url;
      renderPanel(doc);
    }
  });

  if (!languageListener) {
    languageListener = () => renderPanel(doc);
    window.addEventListener('tofu:language-change', languageListener);
  }

  state.loading = true;
  renderPanel(doc);

  const [keysRes, hooksRes] = await Promise.allSettled([
    keysApi()?.list() ?? Promise.resolve({ keys: [] }),
    webhooksApi()?.list() ?? Promise.resolve({ subs: [] }),
  ]);
  if (current !== generation) return;

  state.loading = false;
  state.keys = keysRes.status === 'fulfilled' && Array.isArray(keysRes.value?.keys)
    ? keysRes.value.keys
    : [];
  state.webhooks = hooksRes.status === 'fulfilled' && Array.isArray(hooksRes.value?.subs)
    ? hooksRes.value.subs
    : [];
  renderPanel(doc);
}

export function destroyIntegrationsTab(): void {
  generation += 1;
  unsubscribeStore?.();
  unsubscribeStore = null;
  if (languageListener) {
    window.removeEventListener('tofu:language-change', languageListener);
    languageListener = null;
  }
}

export function resetIntegrationsPanelForTests(): void {
  destroyIntegrationsTab();
  state = createInitialState();
}

const bridge = featureRegistry as unknown as Record<string, unknown>;
bridge._populateIntegrationsTab = () => { void populateIntegrationsTab(); };
bridge._destroyIntegrationsTab = () => destroyIntegrationsTab();

/** Build a live Remote Access callback URL block for inbound channel panels (Feishu / Webhook). */
export function buildChannelCallbackBox(
  channel: 'feishu' | 'webhook',
  labelKey: I18nKey,
): { el: HTMLElement; dispose: () => void } {
  const path = `/api/v4/channels/${channel}/inbound`;
  const box = el('div', 'channel-callback-box');
  box.dataset.channelCallback = channel;

  const head = el('div', 'channel-callback-head');
  const title = el('span', 'channel-callback-title', (t as (key: string) => string)(labelKey));
  const pill = el('span', 'dev-int-status-pill');
  head.append(title, pill);

  const urlBar = el('div', 'dev-int-url-bar');
  const code = el('code', 'dev-int-url-code');
  let currentUrl = '';
  const copyBtn = createButton({
    label: t('settings.integrations.copy'),
    variant: 'secondary',
    size: 'sm',
    onClick: () => { if (currentUrl) void copyWithToast(currentUrl); },
  });
  const tunnelBtn = createButton({
    label: t('settings.integrations.configureTunnel'),
    variant: 'ghost',
    size: 'sm',
    onClick: openRemoteAccessConsole,
  });
  urlBar.append(code, copyBtn, tunnelBtn);
  box.append(head, urlBar);

  const apply = (snap: DevicesSnapshot) => {
    const { active, url } = readRemoteAccessFromSnapshot(snap);
    const base = resolvePublicBaseUrl(active, url);
    currentUrl = `${base}${path}`;
    code.textContent = currentUrl;
    const isLive = active && Boolean(url);
    pill.className = `dev-int-status-pill ${isLive ? 'is-live' : 'is-warn'}`;
    pill.textContent = isLive
      ? t('settings.integrations.tunnelLive')
      : t('settings.integrations.tunnelLocalOnly');
  };

  let unsub: () => void = () => {};
  try {
    const store = getDevicesStore();
    apply(store.snapshot());
    unsub = store.subscribe(apply);
  } catch {
    const base = resolvePublicBaseUrl(false, '');
    currentUrl = `${base}${path}`;
    code.textContent = currentUrl;
    pill.className = 'dev-int-status-pill is-warn';
    pill.textContent = t('settings.integrations.tunnelLocalOnly');
  }
  return { el: box, dispose: unsub };
}
