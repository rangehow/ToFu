/** Executive Commercial Operations & License Command Center for `/admin`.
 *
 * Talks exclusively to the pure-Rust `/api/v4/licensing/admin/*` and
 * `/api/v4/auth/*` endpoints on `tofu-front-host` (enforced fail-closed with
 * `admin` scope). Decomposed into focused view modules under `./studio/`:
 *   - `studio/types.ts`            types, offer presets, formatters, CSV/outreach builders
 *   - `studio/overview-views.ts`   blocked/login panel, key vault, KPIs, smart radar, charts
 *   - `studio/mint-view.ts`        smart mint workbench + issuer overview composition
 *   - `studio/management-views.ts` order ledger, Customer 360 CRM, token inspector, release guide
 *   - `studio/drawer-view.ts`      slide-over order/customer drawer with document Escape handling
 */

import { accessHelp, addPreflight, canLookup, canSign, isAuthorizedIssuerMode } from './preflight';
import { subscriptionLedger, type Fulfillment } from './subscriptions';
import {
  buildCustomerProfiles,
  computeFinancialSummary,
  type CustomerProfile,
} from './analytics';
import { ApiError } from '../api/transport';
import {
  defaultPorts,
  fmtDate,
  loadChecklist,
  minorUnits,
  MINT_PRESETS,
  type AdminMintPayload,
  type AdminOverview,
  type Payment,
  type StudioConsoleContext,
  type StudioConsolePorts,
  type StudioConsoleState,
  type SubTab,
} from './studio/types';
import { renderBlockedPanel } from './studio/overview-views';
import { renderIssuerView } from './studio/mint-view';
import {
  renderCustomersView,
  renderDeployView,
  renderInspectorView,
  renderLedger,
} from './studio/management-views';
import { renderDrawer } from './studio/drawer-view';

export {
  buildCsvExport,
  buildCustomerDeliveryMessage,
  buildSalesCsv,
  type AdminMintPayload,
  type AdminMintResult,
  type AdminOverview,
  type AdminStats,
  type AuthModeStatus,
  type IssuedLicenseRecord,
  type IssuerPublicSummary,
  type StudioConsolePorts,
} from './studio/types';

export function mountStudioAdminConsole(
  container: HTMLElement,
  ports: StudioConsolePorts = defaultPorts(),
) {
  const doc = container.ownerDocument;
  const state: StudioConsoleState = {
    overview: null,
    blocked: '',
    blockedCode: '',
    authState: null,
    setupNotice: null,
    setupBusy: false,
    lastMinted: [],
    activeSubTab: 'issuer',
    renewal: null,
    filter: 'all',
    sortMode: 'newest',
    trendRange: '30d',
    trendMetric: 'cny',
    customerSegment: 'all',
    customerSearch: '',
    inspectorInput: '',
    drawerOrderId: null,
    drawerCustomerId: null,
    drawerOutreach: 'delivery_zh',
    smartPasteFeedback: '',
    confirmation: null,
    activePreset: MINT_PRESETS[0],
    searchQuery: '',
    notice: null,
    busy: false,
    checklist: loadChecklist(),
    draft: null,
    orderNumber: '',
  };

  // Each denial retires all work started under the previous authorization.
  // A successful recheck must never make those pending responses current again.
  let session = 0;
  let drawerCleanup: (() => void) | null = null;
  let noticeSlot: HTMLElement | null = null;

  function registerDrawerCleanup(cleanup: (() => void) | null): void {
    if (drawerCleanup) {
      const prev = drawerCleanup;
      drawerCleanup = null;
      prev();
    }
    drawerCleanup = cleanup;
  }

  function el<K extends keyof HTMLElementTagNameMap>(
    tag: K,
    className = '',
    text = '',
  ): HTMLElementTagNameMap[K] {
    const node = doc.createElement(tag);
    if (className) node.className = className;
    if (text) node.textContent = text;
    return node;
  }

  function externalLink(href: string, label: string, className = 'btn btn-secondary btn-sm'): HTMLAnchorElement {
    const a = el('a', className, label);
    a.href = href;
    a.target = '_blank';
    a.rel = 'noopener noreferrer';
    return a;
  }

  function downloadCsv(csv: string, filename: string): void {
    const blob = new Blob([csv], { type: 'text/csv;charset=utf-8;' });
    const url = URL.createObjectURL(blob);
    const a = doc.createElement('a');
    a.href = url;
    a.download = filename;
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  function syncNoticeSlot(): void {
    if (!noticeSlot) return;
    noticeSlot.replaceChildren();
    if (state.notice) {
      const banner = el('div', `sc-notice sc-notice--${state.notice.tone}`, state.notice.text);
      banner.setAttribute('role', 'status');
      noticeSlot.append(banner);
    }
  }

  function setNotice(tone: 'ok' | 'error' | null, text = ''): void {
    state.notice = tone && text ? { tone, text } : null;
    // Update the notice slot in place when mounted so copying a key or showing
    // feedback never tears down active form DOM or discards unsaved input.
    if (noticeSlot && noticeSlot.isConnected && state.overview) {
      syncNoticeSlot();
      return;
    }
    render();
  }

  function copied(ok: boolean): void {
    setNotice(ok ? 'ok' : 'error', ok ? '已复制到剪贴板。' : '剪贴板不可用，请手动复制。');
  }

  function loginUrl(): string {
    const hash = doc.defaultView?.location?.hash || '';
    const next = `/admin${hash.startsWith('#') ? hash : ''}`;
    return `/login?next=${encodeURIComponent(next)}`;
  }

  function goToLogin(): void {
    const url = loginUrl();
    if (ports.navigate) ports.navigate(url);
    else if (doc.defaultView?.location) doc.defaultView.location.assign(url);
  }

  function probeAuthModeForBlocked(currentSession: number): void {
    if (!ports.authMode) return;
    void ports.authMode().then(nextAuth => {
      if (currentSession !== session || state.overview) return;
      state.authState = nextAuth;
      render();
    }).catch(() => {
      // Optional diagnostic only; keep the base blocked panel intact.
    });
  }

  const expiredMessage = '访问已失效，请重新使用管理员凭据登录。';

  function blockConsole(message: string, code = ''): void {
    session++;
    registerDrawerCleanup(null);
    state.busy = false;
    state.setupBusy = false;
    state.blocked = message;
    state.blockedCode = code;
    state.authState = null;
    state.setupNotice = null;
    state.overview = null;
    state.lastMinted = [];
    state.confirmation = null;
    state.drawerOrderId = null;
    state.drawerCustomerId = null;
    state.smartPasteFeedback = '';
    state.draft = state.renewal = state.notice = null;
    state.searchQuery = state.orderNumber = state.customerSearch = state.inspectorInput = '';
    render();
  }

  function handleFailure(started: number, error: unknown): boolean {
    if (started !== session) return true;
    if (!(error instanceof ApiError)) return false;
    const code = String(error.problem?.code ?? error.code ?? '');
    if (![401, 403].includes(error.status) && !(error.status === 409 && code === 'issuer_key_mismatch')) return false;
    const resolvedCode = code || (error.status === 401 ? 'unauthorized' : 'forbidden');
    blockConsole(accessHelp[code] ?? expiredMessage, resolvedCode);
    if (resolvedCode === 'license_private_issuer_required' || resolvedCode === 'unauthorized') {
      probeAuthModeForBlocked(session);
    }
    return true;
  }

  function expireSession(): void {
    blockConsole(expiredMessage, 'unauthorized');
  }

  function finishAction(started: number): void {
    if (started !== session) return;
    state.busy = false;
    render();
  }

  function acceptOverview(started: number, next: AdminOverview): boolean {
    if (started !== session) return false;
    if (!isAuthorizedIssuerMode(next.preflight?.auth_mode)) {
      blockConsole('无法确认签发环境。请更新签发服务，在个人 open 或 private 模式的本机管理台访问。', 'license_private_issuer_required');
      return false;
    }
    state.overview = next;
    return true;
  }

  async function refresh(): Promise<boolean> {
    const started = session;
    try {
      if (!acceptOverview(started, await ports.overview())) return true;
      state.blocked = '';
      state.blockedCode = '';
      state.authState = null;
      state.setupNotice = null;
      state.lastMinted = [];
      state.confirmation = null;
      state.notice = null;
      render();
      return true;
    } catch (error) {
      if (handleFailure(started, error)) return true;
      if (state.overview) {
        state.overview.preflight = undefined;
        state.lastMinted = [];
        state.notice = { tone: 'error', text: '刷新失败，已暂停发码。请检查服务和 licensing 目录后重试。' };
      } else {
        state.blocked = '无法检查签发服务。请检查 licensing 目录的权限与密钥文件，恢复可信备份后重试。';
        state.blockedCode = 'unavailable';
      }
      render();
      return false;
    }
  }

  async function recheck(): Promise<void> {
    if (state.busy) return;
    const started = session;
    state.busy = true;
    render();
    try { await refresh(); } finally { finishAction(started); }
  }

  async function handleInlineLogin(form: HTMLFormElement): Promise<void> {
    if (state.setupBusy || !ports.login) return;
    const fd = new FormData(form);
    const email = String(fd.get('login_email') || '').trim();
    const password = String(fd.get('login_password') || '');
    if (!email || !password) {
      state.setupNotice = { tone: 'error', text: '请填写管理员邮箱和密码。' };
      render();
      return;
    }
    const started = session;
    const shouldSwitchPrivate = state.authState?.mode === 'open' && !state.authState.env_locked && Boolean(ports.setAuthMode);
    state.setupBusy = true;
    state.setupNotice = null;
    render();
    try {
      await ports.login({ email, password });
      if (started !== session) return;
      if (shouldSwitchPrivate && ports.setAuthMode) {
        await ports.setAuthMode('private');
        if (started !== session) return;
      }
      state.setupBusy = false;
      const unlocked = await refresh();
      if (unlocked) return;
      if (started === session && !state.overview) {
        state.setupNotice = {
          tone: 'error',
          text: '账号已登录，但签发台仍受环境模式限制。请确认未设置 TOFU_AUTH_MODE=open 环境变量后重试。',
        };
        render();
      }
    } catch (error) {
      if (started !== session) return;
      state.setupBusy = false;
      state.setupNotice = {
        tone: 'error',
        text: error instanceof Error && error.message ? error.message : '登录失败，请检查管理员邮箱和密码。',
      };
      render();
    }
  }

  async function handleSaveCredentials(form: HTMLFormElement, thenEnablePrivate: boolean): Promise<void> {
    if (state.setupBusy || !ports.setOwnerCredentials) return;
    const fd = new FormData(form);
    const email = String(fd.get('owner_email') || '').trim();
    const password = String(fd.get('owner_password') || '');
    const confirm = String(fd.get('owner_confirm') || '');
    if (!email || !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email)) {
      state.setupNotice = { tone: 'error', text: '请填写有效的管理员邮箱。' };
      render();
      return;
    }
    if (password.length < 8) {
      state.setupNotice = { tone: 'error', text: '密码至少需要 8 位字符。' };
      render();
      return;
    }
    if (password !== confirm) {
      state.setupNotice = { tone: 'error', text: '两次输入的密码不一致。' };
      render();
      return;
    }
    const started = session;
    state.setupBusy = true;
    state.setupNotice = null;
    render();
    try {
      const updated = await ports.setOwnerCredentials({ email, password });
      if (started !== session) return;
      state.authState = {
        ...(state.authState ?? {}),
        ...updated,
        owner_email: updated.owner_email ?? email,
        owner_password_configured: true,
        owner_password_invalid: false,
      };
      if (thenEnablePrivate) {
        if (ports.login) {
          await ports.login({ email, password });
          if (started !== session) return;
        }
        if (ports.setAuthMode) {
          await ports.setAuthMode('private');
          if (started !== session) return;
        }
        state.setupBusy = false;
        if (ports.login) {
          await refresh();
        } else {
          goToLogin();
        }
        return;
      }
      state.setupNotice = { tone: 'ok', text: `已保存管理员密码（${email}）。现在可以在上方直接输入该密码登录进入签发台。` };
    } catch (error) {
      if (started !== session) return;
      state.setupBusy = false;
      state.setupNotice = {
        tone: 'error',
        text: error instanceof Error && error.message ? error.message : '保存管理员密码失败。',
      };
    } finally {
      if (started === session) {
        state.setupBusy = false;
        render();
      }
    }
  }

  async function handleInitKey(rotate: boolean): Promise<void> {
    if (state.busy || !state.overview || !isAuthorizedIssuerMode(state.overview.preflight?.auth_mode) || (rotate && !canSign(state.overview))) return;
    const started = session;
    state.busy = true;
    state.lastMinted = [];
    render();
    try {
      const key = await ports.initKey(rotate);
      if (started !== session) return;
      if (!acceptOverview(started, await ports.overview())) return;
      state.notice = {
        tone: 'ok',
        text: rotate
          ? `已轮换签名密钥（${key.key_id}）。请把最新公钥列表重新粘贴到 GitHub 变量并打包。`
          : `已生成并登记 Ed25519 公钥（${key.key_id}）。现在可以直接发码，并把公钥粘进 GitHub 变量发布商业包。`,
      };
    } catch (error: unknown) {
      if (handleFailure(started, error)) return;
      if (state.overview) state.overview.preflight = undefined;
      state.notice = {
        tone: 'error',
        text: '无法确认密钥操作结果，已暂停发码。请重新检查密钥 ID 和公钥，确认前不要重复操作。',
      };
    } finally {
      finishAction(started);
    }
  }

  async function handleMintSubmit(form: HTMLFormElement): Promise<void> {
    if (state.busy) return;
    const fd = new FormData(form);
    state.draft = fd;
    const tier = (String(fd.get('tier') || 'pro') as 'pro' | 'lab' | 'enterprise');
    const ownerPrefix = String(fd.get('owner_prefix') || 'customer').trim() || 'customer';
    const displayName = String(fd.get('display_name') || '').trim();
    const billingEmail = String(fd.get('billing_email') || '').trim();
    const orderRef = String(fd.get('order_ref') || '').trim();
    const note = String(fd.get('note') || '').trim();
    const seats = Number(fd.get('seats') || 1);
    const days = Number(fd.get('days') || 365);
    const graceDays = Number(fd.get('grace_days') || 0);
    const count = Number(fd.get('count') || 1);
    const currency = String(fd.get('currency') || '');
    const amountRaw = String(fd.get('amount') || '').trim();
    const costRaw = String(fd.get('cost') || '').trim();

    let payment: Payment | undefined;
    try {
      if (currency === 'CNY' || currency === 'USD') {
        if (!orderRef) throw new Error('记入收款时必须填写订单号，以便防重复和对账。');
        if (!amountRaw) throw new Error('记入收款时请填写实收金额。');
        const amount_minor = minorUnits(amountRaw);
        if (amount_minor <= 0) throw new Error('实收金额必须大于 0。');
        const cost_minor = costRaw ? minorUnits(costRaw) : undefined;
        payment = { currency, amount_minor, ...(cost_minor != null ? { cost_minor } : {}) };
      } else if (amountRaw || costRaw) {
        throw new Error('填写金额或成本前，请先选择收款币种（CNY 或 USD）。');
      }
      if (state.renewal && !payment) throw new Error('续期必须先核实新付款并填写订单号与金额。');
      if (payment && days < 1) throw new Error('付费订单有效期至少 1 天。');
    } catch (error) {
      setNotice('error', error instanceof Error ? error.message : '参数无效');
      return;
    }

    const payload: AdminMintPayload = {
      ...(state.renewal ? { renew_license_id: state.renewal.license_id, ...(state.renewal.tenant_id ? { tenant_id: state.renewal.tenant_id } : {}) } : {}),
      tier: state.renewal ? state.renewal.tier : tier,
      owner_prefix: state.renewal ? state.renewal.owner_user_id : ownerPrefix,
      ...(displayName || state.renewal?.display_name ? { display_name: state.renewal ? (state.renewal.display_name ?? undefined) : displayName } : {}),
      ...(billingEmail || state.renewal?.billing_email ? { billing_email: state.renewal ? (state.renewal.billing_email ?? undefined) : billingEmail } : {}),
      seats: state.renewal ? state.renewal.seats : seats,
      days,
      grace_days: graceDays,
      count: state.renewal ? 1 : count,
      ...(orderRef ? { order_ref: orderRef } : {}),
      ...(note ? { note } : {}),
      ...(payment ? { payment } : {}),
    };
    await issue(payload);
  }

  async function issue(payload: AdminMintPayload | { afdian_order: string; renew_license_id?: string }): Promise<void> {
    if (state.busy || !state.overview || ('afdian_order' in payload ? !canLookup(state.overview) : !canSign(state.overview))) return;
    const started = session;
    state.busy = true;
    state.notice = null;
    state.lastMinted = [];
    render();
    try {
      const result = await ports.mint(payload);
      if (started !== session) return;
      state.lastMinted = result.minted;
      state.draft = null;
      state.renewal = null;
      state.orderNumber = '';
      state.smartPasteFeedback = '';
      try {
        if (!acceptOverview(started, await ports.overview())) return;
        state.notice = {
          tone: 'ok',
          text: `成功签发 ${result.minted.length} 份授权码！右侧可直接一键复制发货话术发给买家。`,
        };
      } catch (refreshError) {
        if (handleFailure(started, refreshError)) return;
        state.notice = {
          tone: 'error',
          text: `已签发 ${result.minted.length} 份授权码，但台账刷新失败。请先保存右侧授权码，再手动刷新核对。`,
        };
      }
    } catch (error: unknown) {
      if (handleFailure(started, error)) return;
      state.notice = {
        tone: 'error',
        text: error instanceof Error ? error.message : '签发失败',
      };
    } finally {
      finishAction(started);
    }
  }

  async function handleToggleRevoke(licenseId: string, currentlyRevoked: boolean): Promise<void> {
    if (state.busy) return;
    const started = session;
    state.busy = true;
    state.notice = null;
    render();
    try {
      const next = currentlyRevoked ? await ports.unrevoke(licenseId) : await ports.revoke(licenseId);
      if (!acceptOverview(started, next)) return;
      state.notice = {
        tone: 'ok',
        text: currentlyRevoked ? `已恢复授权 ${licenseId}` : `已吊销授权 ${licenseId}。离线客户需同步吊销列表，退款须在原渠道处理。`,
      };
    } catch (error: unknown) {
      if (handleFailure(started, error)) return;
      state.notice = {
        tone: 'error',
        text: error instanceof Error ? error.message : '操作失败',
      };
    } finally {
      finishAction(started);
    }
  }

  async function fulfill(record: typeof state.lastMinted[number], action: Fulfillment): Promise<void> {
    if (state.busy || !state.overview) return;
    const started = session;
    state.busy = true;
    state.confirmation = null;
    state.notice = null;
    state.lastMinted = [];
    render();
    try {
      if (!acceptOverview(started, await ports.fulfill(record.license_id, action))) return;
      if (state.renewal?.license_id === record.license_id) state.renewal = null;
      state.notice = {
        tone: 'ok',
        text: action === 'delivered'
          ? '已记录交付时间。买家可在设置中粘贴激活码。'
          : '已记录全额退款并吊销授权。请同步吊销列表和会员服务台账。',
      };
    } catch (error) {
      if (handleFailure(started, error)) return;
      state.notice = { tone: 'error', text: error instanceof Error ? error.message : '记录失败。请刷新台账后核对。' };
    } finally {
      finishAction(started);
    }
  }

  function startRenewal(item: typeof state.lastMinted[number]): void {
    state.renewal = item;
    state.draft = null;
    state.orderNumber = '';
    state.confirmation = null;
    state.drawerOrderId = null;
    state.drawerCustomerId = null;
    state.notice = null;
    state.lastMinted = [];
    state.activeSubTab = 'issuer';
    state.activePreset = MINT_PRESETS.find(p => p.tier === item.tier) ?? MINT_PRESETS[0];
    render();
    container.querySelector<HTMLElement>('[name=order_ref], [name=afdian_order]')?.focus();
  }

  function prefillForCustomer(profile: CustomerProfile): void {
    state.renewal = null;
    state.drawerCustomerId = null;
    state.drawerOrderId = null;
    state.activeSubTab = 'issuer';
    const nextDraft = new FormData();
    const preset = MINT_PRESETS.find(p => p.tier === profile.highestTier) ?? MINT_PRESETS[0];
    state.activePreset = preset;
    nextDraft.set('tier', preset.tier);
    nextDraft.set('seats', String(preset.seats));
    nextDraft.set('days', String(preset.days));
    nextDraft.set('grace_days', '0');
    nextDraft.set('count', '1');
    nextDraft.set('owner_prefix', profile.ownerId || preset.ownerPrefix);
    nextDraft.set('display_name', profile.name);
    if (profile.email) nextDraft.set('billing_email', profile.email);
    nextDraft.set('currency', '');
    nextDraft.set('amount', '');
    nextDraft.set('cost', '');
    nextDraft.set('order_ref', '');
    nextDraft.set('note', `老客户复购 / 增购 · ${profile.name}`);
    state.draft = nextDraft;
    state.notice = { tone: 'ok', text: `已为客户「${profile.name}」预填发码表单，请选择收款快捷模板或直接填写金额。` };
    render();
  }

  const ctx: StudioConsoleContext = {
    doc,
    container,
    ports,
    state,
    el,
    externalLink,
    downloadCsv,
    copied,
    setNotice,
    render,
    goToLogin,
    refresh,
    recheck,
    handleInlineLogin,
    handleSaveCredentials,
    handleInitKey,
    handleMintSubmit,
    issue,
    handleToggleRevoke,
    fulfill,
    startRenewal,
    prefillForCustomer,
    registerDrawerCleanup,
  };

  function render(): void {
    registerDrawerCleanup(null);
    noticeSlot = null;
    container.replaceChildren();
    if (!state.overview) {
      if (state.blocked) renderBlockedPanel(ctx);
      return;
    }

    const ledger = subscriptionLedger(state.overview);
    const customers = buildCustomerProfiles(state.overview);
    const fin = computeFinancialSummary(state.overview);

    const wrap = el('div', 'sc-root');
    const header = el('div', 'sc-header');
    const titleWrap = el('div', 'sc-title-block');
    titleWrap.append(
      el('span', 'sc-eyebrow', 'TOFU STUDIO · COMMERCIAL COMMAND CENTER'),
      el('h2', 'sc-title', 'ToFu Studio 授权与商业运营中心'),
      el('p', 'sc-subtitle', `在用 ${fin.totalActiveSeats} 席 · ${customers.length} 位客户 · 交付率 ${fin.deliveryRatePct}% · 签发机时间 ${fmtDate(ledger.now)}`),
    );

    const rightHeader = el('div', 'sc-header-right');
    const tabs = el('div', 'sc-subtabs');
    const tabDefs: Array<{ id: SubTab; label: string; count?: number; urgent?: boolean }> = [
      { id: 'issuer', label: '总览与发码' },
      { id: 'orders', label: '订单台账', count: ledger.counts.pending > 0 ? ledger.counts.pending : state.overview.issued.length, urgent: ledger.counts.pending > 0 },
      { id: 'customers', label: '客户档案', count: customers.length },
      { id: 'inspector', label: '授权体检' },
      { id: 'deploy', label: '发布与安全' },
    ];
    for (const tDef of tabDefs) {
      const btn = el('button', 'btn btn-sm', '');
      btn.type = 'button';
      btn.dataset.active = String(state.activeSubTab === tDef.id);
      btn.dataset.studioSubtab = tDef.id;
      btn.append(doc.createTextNode(tDef.label));
      if (tDef.count != null && tDef.count > 0) {
        const pill = el('span', 'sc-tab-pill' + (tDef.urgent ? ' sc-tab-pill--urgent' : ''), tDef.urgent ? `${tDef.count} 待发` : String(tDef.count));
        btn.append(pill);
      }
      btn.addEventListener('click', () => {
        state.confirmation = null;
        state.activeSubTab = tDef.id;
        render();
      });
      tabs.append(btn);
    }

    rightHeader.append(tabs);
    header.append(titleWrap, rightHeader);
    wrap.append(header);

    noticeSlot = el('div', 'sc-notice-slot');
    syncNoticeSlot();
    wrap.append(noticeSlot);

    addPreflight(wrap, state.overview, state.activeSubTab === 'deploy', () => { void recheck(); }, state.busy);

    if (state.activeSubTab === 'issuer') {
      renderIssuerView(ctx, wrap);
    } else if (state.activeSubTab === 'orders') {
      renderLedger(ctx, wrap, state.overview);
    } else if (state.activeSubTab === 'customers') {
      renderCustomersView(ctx, wrap, state.overview);
    } else if (state.activeSubTab === 'inspector') {
      renderInspectorView(ctx, wrap, state.overview);
    } else {
      renderDeployView(ctx, wrap);
    }

    renderDrawer(ctx, wrap, state.overview);
    container.append(wrap);
  }

  function openOrders(): void {
    state.confirmation = null;
    state.activeSubTab = 'orders';
    render();
  }

  function destroy(): void {
    session++;
    registerDrawerCleanup(null);
    noticeSlot = null;
    container.replaceChildren();
  }

  return { refresh, openOrders, expireSession, destroy };
}
