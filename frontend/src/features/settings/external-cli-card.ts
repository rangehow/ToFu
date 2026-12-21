/** Reusable Settings cards for registered local coding CLIs (`command_code`,
 * `codex`, `claude`, `qwen`, `kiro`, `copilot`, `gemini`).
 *
 * All local CLIs own their own credentials; ToFu never reads vendor tokens and
 * never executes unverified remote install scripts. Reads use the zero-spawn
 * `GET /api/v4/oauth/external-clis` inventory, while explicit user clicks run
 * `POST /api/v4/oauth/external-clis/probe` to probe the CLI, cache its model
 * catalog, and reconcile it into `model-routing/v2`.
 */
import type {
  ExternalCliEntry,
  ExternalCliModel,
  ExternalCliState,
  createOauthEndpoints,
} from '../../api/endpoint-registry/oauth';
import {brandIconHtml} from '../../core/model-brand-icons';
import {featureRegistry} from '../../feature-registry';
import {t} from '../../i18n';
import {createLifecycleScope, type LifecycleScope} from '../../lifecycle';
import {createButton} from '../../ui';
import type {SettingsReadSession} from './panel-read-session';

const STANDALONE_LOCAL_CLIS = ['qwen', 'kiro', 'copilot', 'gemini'] as const;

export interface ExternalCliCardOptions {
  subscription: string;
  driver?: string;
  title?: string;
  brand?: string;
}

function isZhLocale(): boolean {
  const lang = (document.documentElement?.lang || navigator.language || '').toLowerCase();
  return lang.startsWith('zh');
}

function localized(zh: string, en: string): string {
  return isZhLocale() ? zh : en;
}

function stateBadgeText(state: ExternalCliState, pending: boolean): string {
  if (pending) return t('settings.loadingStatus');
  switch (state) {
    case 'ready':
      return localized('已就绪', 'Ready');
    case 'installed_unprobed':
      return localized('已安装（待探测）', 'Installed (unprobed)');
    case 'missing_cli':
      return localized('未安装', 'Not installed');
    case 'login_required':
      return localized('需在 CLI 登录', 'CLI sign-in required');
    case 'unsupported':
      return localized('当前环境不支持', 'Unsupported');
    default:
      return localized('不可用', 'Unavailable');
  }
}

function notifyModelRoutingChanged(): void {
  const registry = featureRegistry as unknown as {
    _loadModelRoutingAuthority?: (preserveDraft?: boolean) => Promise<unknown>;
    _refreshSubscriptionModelCatalog?: () => Promise<unknown>;
  };
  try {
    void registry._loadModelRoutingAuthority?.(true);
  } catch { /* non-fatal when Providers tab is closed */ }
  try {
    void registry._refreshSubscriptionModelCatalog?.();
  } catch { /* non-fatal */ }
}

function emitExtModelsEvent(entry: ExternalCliEntry, models: ExternalCliModel[]): void {
  window.dispatchEvent(new CustomEvent('tofu:ext-models', {
    detail: {
      runtime: entry.driver,
      subscription: entry.subscription,
      label: entry.label,
      brand: entry.brand,
      connected: true,
      refreshing: false,
      models,
    },
  }));
}

function getOauthApi(): ReturnType<typeof createOauthEndpoints> | undefined {
  return (featureRegistry.Api as {oauth?: ReturnType<typeof createOauthEndpoints>} | undefined)?.oauth;
}

async function copyText(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch { /* fallback below */ }
  return false;
}

function buildCliCardDom(options: ExternalCliCardOptions) {
  const card = document.createElement('section');
  card.className = 'oauth-provider-card';
  card.dataset.externalCliSubscription = options.subscription;
  card.setAttribute('aria-label', options.title || options.subscription);

  const header = document.createElement('div');
  header.className = 'oauth-provider-header';

  const icon = document.createElement('span');
  icon.className = 'oauth-provider-icon';
  icon.setAttribute('aria-hidden', 'true');
  icon.innerHTML = brandIconHtml(options.brand || options.subscription, 20);

  const name = document.createElement('h4');
  name.className = 'oauth-provider-name';
  name.tabIndex = -1;
  name.textContent = options.title || `${options.subscription} CLI`;

  const method = document.createElement('span');
  method.className = 'oauth-account-method';
  method.textContent = t('settings.subscriptionAccountMethodCli');

  const protoBadge = document.createElement('span');
  protoBadge.className = 'oauth-account-method';
  protoBadge.hidden = true;

  const status = document.createElement('span');
  status.setAttribute('role', 'status');
  status.className = 'oauth-status-badge';

  const actions = document.createElement('div');
  actions.className = 'oauth-provider-actions';

  const probeBtn = createButton({
    label: localized('探测并同步模型', 'Probe & Sync Catalog'),
    variant: 'primary',
    size: 'sm',
    wrap: true,
  });
  const manageBtn = createButton({
    label: t('settings.oauthManageCliModels'),
    size: 'sm',
    wrap: true,
  });
  manageBtn.hidden = true;

  const docsLink = document.createElement('a');
  docsLink.className = 'oauth-header-link-pill';
  docsLink.target = '_blank';
  docsLink.rel = 'noopener noreferrer';
  docsLink.hidden = true;

  actions.append(probeBtn, manageBtn, docsLink);
  header.append(icon, name, method, protoBadge, status, actions);

  const summary = document.createElement('p');
  summary.className = 'oauth-provider-desc';
  summary.setAttribute('aria-live', 'polite');

  const installRow = document.createElement('div');
  installRow.className = 'oauth-inline-row';
  installRow.hidden = true;
  const installInput = document.createElement('input');
  installInput.type = 'text';
  installInput.readOnly = true;
  installInput.className = 'oauth-manual-input';
  const copyBtn = createButton({
    label: localized('复制安装命令', 'Copy install command'),
    size: 'sm',
    wrap: true,
  });
  installRow.append(installInput, copyBtn);

  card.append(header, summary, installRow);
  return {
    card, icon, name, method, protoBadge, status, probeBtn, manageBtn, docsLink,
    summary, installRow, installInput, copyBtn,
  };
}

function applyEntryToCard(
  dom: ReturnType<typeof buildCliCardDom>,
  entry: ExternalCliEntry | null,
  pending: boolean,
  feedback: string,
): void {
  const state: ExternalCliState = entry?.state || 'unavailable';
  const badgeCls = pending
    ? ' pending'
    : state === 'ready'
      ? ' authenticated'
      : state === 'login_required'
        ? ' error'
        : '';
  dom.status.className = `oauth-status-badge${badgeCls}`;
  dom.status.textContent = stateBadgeText(state, pending);

  dom.method.textContent = t('settings.subscriptionAccountMethodCli');
  if (entry?.label) dom.name.textContent = entry.label;
  if (entry?.brand) dom.icon.innerHTML = brandIconHtml(entry.brand, 20);
  if (entry?.protocol) {
    dom.protoBadge.textContent = entry.protocol;
    dom.protoBadge.hidden = false;
  } else {
    dom.protoBadge.hidden = true;
  }

  dom.probeBtn.textContent = state === 'ready'
    ? localized('重新探测并同步', 'Refresh & Sync Catalog')
    : localized('探测并同步模型', 'Probe & Sync Catalog');
  dom.probeBtn.disabled = pending || state === 'unsupported';
  dom.probeBtn.hidden = state === 'unsupported';

  const models = Array.isArray(entry?.models) ? entry.models : [];
  dom.manageBtn.textContent = t('settings.oauthManageCliModels');
  dom.manageBtn.hidden = state !== 'ready' || models.length === 0;
  dom.manageBtn.disabled = pending;

  if (entry?.docs_url) {
    dom.docsLink.href = entry.docs_url;
    dom.docsLink.textContent = localized('官方文档', 'Docs');
    dom.docsLink.hidden = false;
  } else {
    dom.docsLink.hidden = true;
  }

  const installCmd = (entry?.install_command || '').trim();
  const showInstall = state === 'missing_cli' && installCmd.length > 0;
  dom.installRow.hidden = !showInstall;
  if (showInstall) {
    dom.installInput.value = installCmd;
    dom.copyBtn.textContent = localized('复制安装命令', 'Copy install command');
  }

  if (feedback) {
    dom.summary.textContent = feedback;
    dom.summary.hidden = false;
  } else if (state === 'ready') {
    const freeCount = models.filter(m => m.free).length;
    const modeNote = entry?.supports_mode_c
      ? localized(' · 支持 Mode C 负责人/Worker MCP 工具桥接', ' · Mode C Lead/Worker MCP bridge enabled')
      : '';
    dom.summary.textContent = localized(
      `已缓存 ${models.length} 个模型${freeCount > 0 ? `（含 ${freeCount} 个免费模型）` : ''}${modeNote}`,
      `${models.length} cached model(s)${freeCount > 0 ? ` (${freeCount} free)` : ''}${modeNote}`,
    );
    dom.summary.hidden = false;
  } else if (state === 'installed_unprobed') {
    dom.summary.textContent = localized(
      `已检测到本机命令 ${entry?.executable || ''}，点击「探测并同步模型」拉取 CLI 模型目录并注册到路由。`,
      `Detected local binary ${entry?.executable || ''}. Click "Probe & Sync Catalog" to discover models and register them in model routing.`,
    );
    dom.summary.hidden = false;
  } else if (state === 'login_required') {
    dom.summary.textContent = localized(
      `已检测到 ${entry?.executable || ''}，请先在终端完成该 CLI 官方登录，然后点击重新探测。`,
      `Detected ${entry?.executable || ''}. Sign in via the official CLI in your terminal, then refresh.`,
    );
    dom.summary.hidden = false;
  } else if (state === 'missing_cli') {
    dom.summary.textContent = installCmd
      ? localized(
          `未在主机检测到 ${entry?.executable || ''}，可复制下方官方命令在终端安装后点击探测：`,
          `${entry?.executable || 'CLI'} was not found on this host. Copy the official install command below, install it in your terminal, then probe:`,
        )
      : localized(
          `未在主机检测到 ${entry?.executable || ''}，请参考官方文档完成安装后点击探测。`,
          `${entry?.executable || 'CLI'} was not found on this host. Follow the official docs to install it, then probe.`,
        );
    dom.summary.hidden = false;
  } else if (state === 'unsupported') {
    dom.summary.textContent = localized(
      '本机 CLI 仅在个人单用户 Unix 主机模式下可用。',
      'Local CLI runtimes are available only on a personal Unix host.',
    );
    dom.summary.hidden = false;
  } else {
    dom.summary.textContent = entry?.issue
      ? localized(`探测返回错误：${entry.issue}`, `Probe issue: ${entry.issue}`)
      : '';
    dom.summary.hidden = !dom.summary.textContent;
  }
}

export function mountExternalCliCard(
  panel: HTMLElement,
  session: SettingsReadSession,
  options: ExternalCliCardOptions,
): LifecycleScope {
  const scope = createLifecycleScope();
  const dom = buildCliCardDom(options);
  const current = () => !scope.signal.aborted && session.isCurrent() && dom.card.isConnected;
  let entry: ExternalCliEntry | null = null;
  let pending = false;
  let feedback = '';

  const render = () => applyEntryToCard(dom, entry, pending, feedback);

  async function loadInventory(): Promise<void> {
    const api = getOauthApi();
    if (!api || !current() || pending) return;
    pending = true;
    feedback = '';
    render();
    try {
      const inv = await api.externalClisStatus({signal: scope.signal});
      if (!current()) return;
      if (!inv?.supported) {
        entry = {
          driver: options.driver || '',
          subscription: options.subscription,
          provider_id: `local_cli:${options.subscription}`,
          label: options.title || `${options.subscription} CLI`,
          brand: options.brand || options.subscription,
          protocol: '',
          executable: '',
          installed: false,
          state: 'unsupported',
        };
      } else {
        entry = inv.clis.find(
          c => c.subscription === options.subscription || (options.driver && c.driver === options.driver),
        ) ?? null;
      }
    } catch {
      if (!current()) return;
      entry = null;
    } finally {
      pending = false;
      if (current()) render();
    }
  }

  async function probeAndSync(): Promise<void> {
    const api = getOauthApi();
    if (!api || !current() || pending) return;
    pending = true;
    feedback = '';
    render();
    try {
      const target = options.driver || options.subscription;
      const result = await api.externalCliProbe(target, {signal: scope.signal, refresh: true});
      if (!current()) return;
      entry = result;
      const models = Array.isArray(result.models) ? result.models : [];
      if (result.state === 'ready' && models.length > 0) {
        emitExtModelsEvent(result, models);
        notifyModelRoutingChanged();
      }
    } catch {
      if (!current()) return;
      feedback = localized('探测请求失败，请检查主机日志。', 'Probe request failed; check host logs.');
    } finally {
      pending = false;
      if (current()) render();
    }
  }

  scope.add(() => { dom.card.remove(); });
  scope.listen(session.scope.signal, 'abort', () => scope.destroy(), {once: true});
  scope.listen(window, 'tofu:language-change', render);
  scope.listen(dom.probeBtn, 'click', () => { void probeAndSync(); });
  scope.listen(dom.manageBtn, 'click', () => {
    const providerId = entry?.provider_id || `local_cli:${options.subscription}`;
    (featureRegistry as unknown as {_openProviderFromSubscription?: (id: string) => void})
      ._openProviderFromSubscription?.(providerId);
  });
  scope.listen(dom.copyBtn, 'click', () => {
    const cmd = dom.installInput.value.trim();
    if (!cmd) return;
    void copyText(cmd).then(copied => {
      if (!current()) return;
      if (copied) {
        dom.copyBtn.textContent = localized('已复制', 'Copied');
      }
    });
  });

  render();
  panel.replaceChildren(dom.card);
  void loadInventory();
  return scope;
}

/** Mount the Local Coding CLIs Hub (`qwen`, `kiro`, `copilot`, `gemini`) inside
 * Settings → Subscription Login overview so users can discover installed CLIs,
 * sync their model catalogs into routing in one click, or copy official install
 * commands without hunting for hidden cards. */
export function mountLocalClisHub(
  host: HTMLElement,
  session: SettingsReadSession,
): LifecycleScope {
  const scope = createLifecycleScope();
  const current = () => !scope.signal.aborted && session.isCurrent() && host.isConnected;

  const head = document.createElement('header');
  head.className = 'oauth-directory-group-head';
  const titleRow = document.createElement('div');
  titleRow.className = 'oauth-directory-group-title-row';
  const title = document.createElement('h3');
  title.className = 'oauth-directory-group-title';
  const countEl = document.createElement('span');
  countEl.className = 'oauth-directory-group-count';
  titleRow.append(title, countEl);
  const desc = document.createElement('p');
  desc.className = 'oauth-directory-group-desc';
  head.append(titleRow, desc);

  const list = document.createElement('div');
  list.className = 'oauth-detail-stack';

  let entries: ExternalCliEntry[] = [];
  let supported = true;
  const pendingSubs = new Set<string>();
  const cardDoms = new Map<string, ReturnType<typeof buildCliCardDom>>();

  function renderHeader() {
    title.textContent = localized('本机编码 CLI 生态（ACP 统一接入）', 'Local Coding CLIs (Unified ACP Hub)');
    desc.textContent = localized(
      '复用本机已登录的编码 CLI 免费或自带额度（Qwen / Kiro / Copilot / Gemini CLI），一键探测并同步模型目录，支持负责人 Mode C 工具桥接与 Worker 并发执行。',
      'Reuse local coding CLI quotas (Qwen / Kiro / Copilot / Gemini CLI) via unified ACP: probe & sync models in one click for chat, Mode C Leads, and Workers.',
    );
    const readyCount = entries.filter(e => e.state === 'ready').length;
    const installedCount = entries.filter(e => e.installed).length;
    countEl.textContent = readyCount > 0
      ? localized(`${readyCount} 已就绪 / ${entries.length}`, `${readyCount} ready / ${entries.length}`)
      : installedCount > 0
        ? localized(`${installedCount} 已安装 / ${entries.length}`, `${installedCount} installed / ${entries.length}`)
        : `${entries.length}`;
  }

  function renderAll() {
    host.hidden = !supported;
    if (!supported) return;
    renderHeader();
    for (const entry of entries) {
      let dom = cardDoms.get(entry.subscription);
      if (!dom) {
        dom = buildCliCardDom({
          subscription: entry.subscription,
          driver: entry.driver,
          title: entry.label,
          brand: entry.brand,
        });
        const sub = entry.subscription;
        scope.listen(dom.probeBtn, 'click', () => { void probeSub(sub); });
        scope.listen(dom.manageBtn, 'click', () => {
          (featureRegistry as unknown as {_openProviderFromSubscription?: (id: string) => void})
            ._openProviderFromSubscription?.(`local_cli:${sub}`);
        });
        scope.listen(dom.copyBtn, 'click', () => {
          const cmd = dom!.installInput.value.trim();
          if (!cmd) return;
          void copyText(cmd).then(copied => {
            if (copied && current()) dom!.copyBtn.textContent = localized('已复制', 'Copied');
          });
        });
        cardDoms.set(sub, dom);
        list.append(dom.card);
      }
      applyEntryToCard(dom, entry, pendingSubs.has(entry.subscription), '');
    }
  }

  async function probeSub(sub: string): Promise<void> {
    const api = getOauthApi();
    if (!api || !current() || pendingSubs.has(sub)) return;
    const existing = entries.find(e => e.subscription === sub);
    pendingSubs.add(sub);
    renderAll();
    try {
      const target = existing?.driver || sub;
      const result = await api.externalCliProbe(target, {signal: scope.signal, refresh: true});
      if (!current()) return;
      const idx = entries.findIndex(e => e.subscription === sub);
      if (idx >= 0) entries[idx] = result;
      else entries.push(result);
      const models = Array.isArray(result.models) ? result.models : [];
      if (result.state === 'ready' && models.length > 0) {
        emitExtModelsEvent(result, models);
        notifyModelRoutingChanged();
      }
    } catch {
      /* keep previous entry visible */
    } finally {
      pendingSubs.delete(sub);
      if (current()) renderAll();
    }
  }

  async function load(): Promise<void> {
    const api = getOauthApi();
    if (!api || !current()) return;
    try {
      const inv = await api.externalClisStatus({signal: scope.signal});
      if (!current()) return;
      supported = Boolean(inv?.supported);
      if (!supported) {
        renderAll();
        return;
      }
      const wanted = new Set<string>(STANDALONE_LOCAL_CLIS);
      entries = (inv.clis || []).filter(c => wanted.has(c.subscription));
      renderAll();
    } catch {
      if (!current()) return;
      supported = false;
      renderAll();
    }
  }

  host.replaceChildren(head, list);
  renderHeader();
  scope.add(() => {
    cardDoms.clear();
    host.replaceChildren();
    host.hidden = true;
  });
  scope.listen(session.scope.signal, 'abort', () => scope.destroy(), {once: true});
  scope.listen(window, 'tofu:language-change', renderAll);
  void load();
  return scope;
}
