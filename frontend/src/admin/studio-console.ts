/** Zero-code Commercial Operations & License Issuer Console for `/admin`.
 *
 * Talks exclusively to the pure-Rust `/api/v4/licensing/admin/*` endpoints on
 * `tofu-front-host` (enforced fail-closed with `admin` scope). Gives a solo
 * indie founder a complete click-only workflow: initialize Ed25519 keys,
 * mint single or batch Pro/Lab/Trial licenses, copy bilingual customer delivery
 * messages, export CSV code pools for Afdian/Gumroad/Paddle, reconcile paid orders,
 * revoke/restore keys, and walk through the zero-code launch checklist.
 */

import { accessHelp, addPreflight, canSign, canLookup, type IssuerPreflight } from './preflight';
import { filters, subscriptionLedger, type Fulfillment, type OrderFilter } from './subscriptions';
import { apiTransport, ApiError } from '../api/transport';

import { createButton, createDisclosureSummary, createField } from '../ui';
import offers from '../../../contracts/commercial_offers_v1.json';

interface Payment {
  currency: 'CNY' | 'USD';
  amount_minor: number;
  cost_minor?: number;
}

function minorUnits(input: string): number {
  if (!/^\d+(?:\.\d{1,2})?$/.test(input)) throw new Error('金额请填写非负数字，最多两位小数。');
  const [units, cents = ''] = input.split('.');
  const result = Number(units + cents.padEnd(2, '0'));
  if (!Number.isSafeInteger(result)) throw new Error('金额超出精确计算范围。');
  return result;
}

function money(currency: Payment['currency'], minor: bigint): string {
  const amount = minor < 0n ? -minor : minor;
  return `${minor < 0n ? '-' : ''}${currency === 'CNY' ? '¥' : '$'}${(amount / 100n).toLocaleString('en-US')}.${String(amount % 100n).padStart(2, '0')}`;
}

function receipts(issued: readonly IssuedLicenseRecord[], currency: Payment['currency']): [string, string, string] {
  const payments = issued.flatMap(r => r.payment?.currency === currency ? [r.payment] : []);
  const gross = payments.reduce((sum, p) => sum + BigInt(p.amount_minor), 0n);
  const refunded = issued.reduce((sum, r) => r.refunded_at && r.payment?.currency === currency
    ? sum + BigInt(r.payment.amount_minor) : sum, 0n);
  const missing = payments.filter(p => p.cost_minor == null).length;
  const cost = payments.reduce((sum, p) => sum + BigInt(p.cost_minor ?? 0), 0n);
  return [`${currency} 净收款 · ${payments.length} 单`, money(currency, gross - refunded),
    (refunded ? `已退款 ${money(currency, refunded)} · ` : '') +
    (missing ? `${missing} 单未录入成本` : `扣除已录成本后 ${money(currency, gross - refunded - cost)}`)];
}

export interface IssuerPublicSummary {
  key_id: string;
  public_key_b64: string;
  created_at: number;
}

export interface IssuedLicenseRecord {
  license_id: string;
  key_id: string;
  tier: 'pro' | 'lab' | 'enterprise';
  owner_user_id: string;
  tenant_id?: string | null;
  renewed_from?: string | null;
  delivered_at?: number | null;
  refunded_at?: number | null;
  display_name?: string | null;
  billing_email?: string | null;
  seats: number;
  max_devices?: number | null;
  issued_at: number;
  expires_at?: number | null;
  grace_until?: number | null;
  order_ref?: string | null;
  note?: string | null;
  token: string;
  revoked: boolean;
  payment?: Payment;
  payment_source?: 'manual' | 'afdian';
}

export interface AdminStats {
  total_issued: number;
  active_pro: number;
  active_lab: number;
  active_enterprise: number;
  revoked_count: number;
  estimated_arr_usd: number;
  estimated_arr_cny: number;
}

export interface AdminOverview {
  as_of?: number;
  afdian_configured?: boolean;
  preflight?: IssuerPreflight;
  issuer: IssuerPublicSummary | null;
  trusted_public_keys: string[];
  revoked_ids: string[];
  stats: AdminStats;
  issued: IssuedLicenseRecord[];
}

export interface AdminMintPayload {
  renew_license_id?: string;
  tenant_id?: string;
  tier: 'pro' | 'lab' | 'enterprise';
  owner_prefix: string;
  display_name?: string;
  billing_email?: string;
  seats?: number;
  max_devices?: number;
  days?: number;
  grace_days?: number;
  order_ref?: string;
  note?: string;
  count?: number;
  payment?: Payment;
}

export interface AdminMintResult {
  key_id: string;
  public_key_b64: string;
  minted: IssuedLicenseRecord[];
}

export interface StudioConsolePorts {
  overview(): Promise<AdminOverview>;
  initKey(rotate?: boolean): Promise<IssuerPublicSummary>;
  fulfill(licenseId: string, action: Fulfillment): Promise<AdminOverview>;
  mint(payload: AdminMintPayload | { afdian_order: string; renew_license_id?: string }): Promise<AdminMintResult>;
  revoke(licenseId: string): Promise<AdminOverview>;
  unrevoke(licenseId: string): Promise<AdminOverview>;
}

const CHECKLIST_STORAGE_KEY = 'tofu.studio.launch_checklist.v2';

interface MintPreset {
  id: string;
  label: string;
  badge: string;
  tier: 'pro' | 'lab' | 'enterprise';
  seats: number;
  days: number;
  ownerPrefix: string;
  note: string;
}

const pro = offers.plans.find(p => p.tier === 'pro')!;
const lab = offers.plans.find(p => p.tier === 'lab')!;
const MINT_PRESETS: readonly MintPreset[] = [
  {
    id: 'pro_earlybird',
    label: 'Pro 早鸟年卡',
    badge: `¥${pro.earlyBirdCny} / $${pro.earlyBirdUsd} · 365天`,
    tier: 'pro',
    seats: 1,
    days: 365,
    ownerPrefix: 'pro_earlybird',
    note: 'Early Bird Annual Pro (China/Global)',
  },
  {
    id: 'pro_annual', label: 'Pro 标准年卡', badge: `¥${pro.priceCnyYearly} / $${pro.priceUsdYearly} · 365天`,
    tier: 'pro', seats: 1, days: 365, ownerPrefix: 'pro_annual', note: 'Annual Pro',
  },
  {
    id: 'pro_student', label: 'Pro 学生年卡', badge: `¥${offers.studentCny} · 需核验资格`,
    tier: 'pro', seats: 1, days: 365, ownerPrefix: 'pro_student', note: 'Student Pro',
  },
  {
    id: 'pro_monthly',
    label: 'Pro 省心月卡',
    badge: `¥${pro.priceCnyMonthly} / $${pro.priceUsdMonthly} · 30天`,
    tier: 'pro',
    seats: 1,
    days: 30,
    ownerPrefix: 'pro_monthly',
    note: 'Monthly Pro Studio',
  },
  {
    id: 'lab_annual',
    label: '高校课题组版',
    badge: `¥${lab.priceCnyYearly} / $${lab.priceUsdYearly} · ${lab.seats}席`,
    tier: 'lab',
    seats: 25,
    days: 365,
    ownerPrefix: 'lab_annual',
    note: 'Research Lab Annual',
  },
  {
    id: 'department', label: '院系年包', badge: `¥${offers.lab.departmentAnnual.CNY} / $${offers.lab.departmentAnnual.USD} · ${offers.lab.departmentSeats}席`,
    tier: 'lab', seats: offers.lab.departmentSeats, days: 365, ownerPrefix: 'department', note: 'Department Annual',
  },
  {
    id: 'lab_pilot',
    label: '课题组 14 天试用',
    badge: '免费试用 · 25席 · 14天',
    tier: 'lab',
    seats: 25,
    days: 14,
    ownerPrefix: 'lab_pilot',
    note: '14-Day University Lab Pilot',
  },
  {
    id: 'enterprise_annual',
    label: '企业私有版',
    badge: `¥${offers.teamAnnualFrom.CNY} / $${offers.teamAnnualFrom.USD} 起`,
    tier: 'enterprise',
    seats: 50,
    days: 365,
    ownerPrefix: 'ent_private',
    note: 'Enterprise Private Deployment & Overlay',
  },
];

const LAUNCH_STEPS = [
  {
    id: 'key',
    title: '1. 隔离签发机，备份密钥',
    detail: '只在私有签发机初始化密钥。加密备份 licensing 目录。用下方配置在编译商业发行版时固定公钥，检查删除运行时配置后仍需激活。客户安装包和会员服务均不得包含私钥。',
  },
  {
    id: 'site',
    title: '2. 先演示一次客户汇报',
    detail: '在 site/index.html 核对示例中的准确率差值，下载任务书。用发行版生成一页可编辑的 PPT，检查图表、出处和备注能否复用。',
  },
  {
    id: 'checkout',
    title: '3. 上架个人 Pro 早鸟年卡',
    detail: '爱发电主页用于了解商品。普通赞助不发码。上架单件数字商品后，在私有签发机配置商品型号和查单凭据，核验商品链接、金额和交付条件后启用官网付款入口。',
  },
  {
    id: 'delivery',
    title: '4. 确认首单交付',
    detail: '从原订单渠道确认买家，向平台查单并签发。按需协助安装、连接模型与首次导出。单独核对退款和支持工时。会员更新须另行绑定已核实的服务账号。',
  },
  {
    id: 'renewal',
    title: '5. 复查使用情况与续费意愿',
    detail: '了解买家下一次汇报是否继续用 ToFu。仅在客户主动提出多人或内网需求后，确认预算、负责人和验收任务，再安排团队试用。',
  },
] as const;

function defaultPorts(): StudioConsolePorts {
  return {
    overview: () => apiTransport.request<AdminOverview>('/api/v4/licensing/admin/overview', {
      method: 'GET',
      onError: 'throw',
    }),
    initKey: (rotate = false) => apiTransport.request<IssuerPublicSummary>('/api/v4/licensing/admin/init-key', {
      method: 'POST',
      json: { rotate },
      onError: 'throw',
    }),
    mint: payload => apiTransport.request<AdminMintResult>('/api/v4/licensing/admin/mint', {
      method: 'POST',
      json: payload,
      onError: 'throw',
    }),
    fulfill: (licenseId, action) => apiTransport.request<AdminOverview>('/api/v4/licensing/admin/fulfillment', {
      method: 'POST', json: { license_id: licenseId, action }, onError: 'throw',
    }),
    revoke: licenseId => apiTransport.request<AdminOverview>('/api/v4/licensing/admin/revoke', {
      method: 'POST',
      json: { license_id: licenseId },
      onError: 'throw',
    }),
    unrevoke: licenseId => apiTransport.request<AdminOverview>('/api/v4/licensing/admin/unrevoke', {
      method: 'POST',
      json: { license_id: licenseId },
      onError: 'throw',
    }),
  };
}

function fmtDate(ts?: number | null): string {
  if (!ts) return '永久';
  try {
    return new Date(ts * 1000).toISOString().replace('T', ' ').replace('.000Z', ' UTC');
  } catch {
    return String(ts);
  }
}

async function copyText(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // ignore
  }
  return false;
}

export function buildCustomerDeliveryMessage(record: IssuedLicenseRecord, lang: 'zh' | 'en'): string {
  const tierName = record.tier === 'lab'
    ? 'ToFu Studio Research Lab'
    : record.tier === 'enterprise'
      ? 'ToFu Studio Enterprise'
      : 'ToFu Studio Pro';
  if (lang === 'en') {
    return [
      `Hi${record.display_name ? ` ${record.display_name}` : ''},`,
      '',
      `Thank you for supporting ToFu Studio! Here is your signed offline Ed25519 license for ${tierName}:`,
      '',
      record.token,
      '',
      'How to activate (works 100% offline):',
      '1. Open ToFu Studio -> Settings -> Edition & License.',
      '2. Paste the license token above and click "Activate Offline License".',
      `3. Seats: ${record.seats} | License ID: ${record.license_id} | Valid until: ${fmtDate(record.expires_at)}`,
      '',
      'Reply anytime if you need help pairing devices or deploying on a lab server!',
    ].join('\n');
  }
  return [
    `${record.display_name ? `${record.display_name} 你好：` : '你好：'}`,
    '',
    `感谢支持 ToFu Studio！以下是你的 ${tierName} 离线 Ed25519 授权码（本地验签，断网也可用）：`,
    '',
    record.token,
    '',
    '激活步骤',
    '1. 打开 ToFu Studio → 左下角「设置」→「版本与授权」；',
    '2. 将上方授权码完整粘贴到激活框并点击「激活离线授权」，核对版本和到期日期；',
    `3. 席位：${record.seats} | 证书号：${record.license_id} | 有效期至：${fmtDate(record.expires_at)}`,
    '',
    '部署或使用中有任何问题随时直接找我！',
  ].join('\n');
}

const csvCell = (v: unknown) => {
  const raw = String(v ?? '');
  return '"' + (/^\s*[=+@-]/.test(raw) ? "'" : '') + raw.replace(/"/g, '""') + '"';
};

/** Reconcile gross receipts against provider statements without exporting a code pool. */
export function buildSalesCsv(records: readonly IssuedLicenseRecord[]): string {
  const lines = ['order_ref,source,issued_at_unix,tier,seats,currency,amount_minor,cost_minor,revoked,expires_at_unix,delivered_at_unix,refunded_at_unix,renewed_from'];
  for (const r of records) {
    if (!r.payment) continue;
    lines.push([r.order_ref, r.payment_source, r.issued_at, r.tier, r.seats,
      r.payment.currency, r.payment.amount_minor, r.payment.cost_minor, r.revoked, r.expires_at,
      r.delivered_at, r.refunded_at, r.renewed_from].map(csvCell).join(','));
  }
  return lines.join('\n');
}

export function buildCsvExport(records: readonly IssuedLicenseRecord[]): string {
  const header = ['license_id', 'tier', 'seats', 'owner_user_id', 'billing_email', 'order_ref', 'expires_at', 'token'];
  const lines = [header.join(',')];
  for (const r of records) {
    lines.push([
      r.license_id,
      r.tier,
      r.seats,
      r.owner_user_id,
      r.billing_email ?? '',
      r.order_ref ?? '',
      r.expires_at ?? '',
      r.token,
    ].map(csvCell).join(','));
  }
  return lines.join('\n');
}

function loadChecklist(): Record<string, boolean> {
  try {
    const raw = window.localStorage.getItem(CHECKLIST_STORAGE_KEY);
    return raw ? JSON.parse(raw) as Record<string, boolean> : {};
  } catch {
    return {};
  }
}

function saveChecklist(map: Record<string, boolean>): void {
  try {
    window.localStorage.setItem(CHECKLIST_STORAGE_KEY, JSON.stringify(map));
  } catch {
    // ignore
  }
}

export function mountStudioAdminConsole(
  container: HTMLElement,
  ports: StudioConsolePorts = defaultPorts(),
) {
  let overview: AdminOverview | null = null;
  let blocked = '';
  let lastMinted: IssuedLicenseRecord[] = [];
  let activeSubTab: 'issuer' | 'orders' | 'deploy' = 'issuer';
  let renewal: IssuedLicenseRecord | null = null;
  let filter: OrderFilter = 'all';
  let confirmation: {record: IssuedLicenseRecord; action: Fulfillment} | null = null;
  let activePreset: MintPreset = MINT_PRESETS[0];
  let searchQuery = '';
  let notice: { tone: 'ok' | 'error'; text: string } | null = null;
  let busy = false;
  // Each denial retires all work started under the previous authorization.
  // A successful recheck must never make those pending responses current again.
  let session = 0;
  const checklist = loadChecklist();
  let draft: FormData | null = null;
  let orderNumber = '';

  function copied(ok: boolean): void {
    setNotice(ok ? 'ok' : 'error', ok ? '已复制。' : '剪贴板不可用，请手动复制。');
  }

  const doc = container.ownerDocument;

  function setNotice(tone: 'ok' | 'error' | null, text = ''): void {
    notice = tone && text ? { tone, text } : null;
    render();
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

  function downloadCsv(csv: string, filename: string): void {
    const blob = new Blob([csv], { type: 'text/csv;charset=utf-8;' });
    const url = URL.createObjectURL(blob);
    const a = doc.createElement('a');
    a.href = url;
    a.download = filename;
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  function handleFailure(started: number, error: unknown): boolean {
    if (started !== session) return true;
    if (!(error instanceof ApiError)) return false;
    const code = String(error.problem?.code ?? error.code);
    if (![401, 403].includes(error.status) && !(error.status === 409 && code === 'issuer_key_mismatch')) return false;
    blockConsole(accessHelp[code] ?? expiredMessage);
    return true;
  }

  const expiredMessage = '访问已失效，请重新使用管理员凭据登录。';

  function expireSession(): void {
    blockConsole(expiredMessage);
  }

  function blockConsole(message: string): void {
    session++;
    busy = false;
    blocked = message;
    overview = null;
    lastMinted = [];
    confirmation = null;
    draft = renewal = notice = null;
    searchQuery = orderNumber = '';
    render();
  }

  function finishAction(started: number): void {
    if (started !== session) return;
    busy = false;
    render();
  }

  function acceptOverview(started: number, next: AdminOverview): boolean {
    if (started !== session) return false;
    if (next.preflight?.auth_mode !== 'private') {
      blockConsole('无法确认私有签发环境。请更新签发服务，在独立设备设置 TOFU_AUTH_MODE=private 后重新登录。');
      return false;
    }
    overview = next;
    return true;
  }

  async function refresh(): Promise<boolean> {
    const started = session;
    try {
      if (!acceptOverview(started, await ports.overview())) return true;
      blocked = '';
      lastMinted = [];
      confirmation = null;
      notice = null;
      render();
      return true;
    } catch (error) {
      if (handleFailure(started, error)) return true;
      if (overview) {
        overview.preflight = undefined;
        lastMinted = [];
        notice = { tone:'error', text:'刷新失败，已暂停发码。请检查服务和 licensing 目录后重试。' };
      } else {
        blocked = '无法检查签发服务。请检查 licensing 目录的权限与密钥文件，恢复可信备份后重试。';
      }
      render();
      return false;
    }
  }

  async function recheck(): Promise<void> {
    if (busy) return;
    const started = session;
    busy = true;
    render();
    try { await refresh(); } finally { finishAction(started); }
  }

  async function handleInitKey(rotate: boolean): Promise<void> {
    if (busy || overview?.preflight?.auth_mode !== 'private' || (rotate && !canSign(overview))) return;
    const started = session;
    busy = true;
    lastMinted = [];
    render();
    try {
      const key = await ports.initKey(rotate);
      if (started !== session) return;
      if (!acceptOverview(started, await ports.overview())) return;
      notice = {
        tone: 'ok',
        text: rotate
          ? `已轮换签名密钥（${key.key_id}）。发行包请同时配置新旧公钥。`
          : `已登记 Ed25519 公钥（${key.key_id}）。请核对发行包公钥配置。`,
      };
    } catch (error: unknown) {
      if (handleFailure(started, error)) return;
      // A lost response can mean that the key changed on disk.
      if (overview) overview.preflight = undefined;
      notice = {
        tone: 'error',
        text: '无法确认密钥操作结果，已暂停发码。请重新检查密钥 ID 和公钥，确认前不要重复操作。',
      };
    } finally {
      finishAction(started);
    }
  }

  async function handleMintSubmit(form: HTMLFormElement): Promise<void> {
    if (busy) return;
    const fd = new FormData(form);
    draft = fd;
    const tier = (String(fd.get('tier') || 'pro') as 'pro' | 'lab' | 'enterprise');
    const ownerPrefix = String(fd.get('owner_prefix') || 'customer').trim() || 'customer';
    const displayName = String(fd.get('display_name') || '').trim();
    const billingEmail = String(fd.get('billing_email') || '').trim();
    const orderRef = String(fd.get('order_ref') || '').trim();
    const note = String(fd.get('note') || '').trim();
    const seats = Number(fd.get('seats'));
    const days = Number(fd.get('days'));
    const count = renewal ? 1 : Number(fd.get('count'));
    try {
      const currency = fd.get('currency');
      const amount = String(fd.get('amount') || '').trim();
      const cost = String(fd.get('cost') || '').trim();
      let payment: Payment | undefined;
      if (amount || cost || currency) {
        if (!orderRef || count !== 1 || !amount || (currency !== 'CNY' && currency !== 'USD')) {
          throw new Error('核款需选择币种、填写实收和唯一订单号，签发数量为 1。');
        }
        payment = { currency, amount_minor: minorUnits(amount), cost_minor: cost ? minorUnits(cost) : undefined };
        if (!payment.amount_minor) throw new Error('实收须大于 0，试用与未售授权请留空。');
      }
      if (payment && days <= 0) throw new Error('已核款订单需要正整数有效天数。');
      if (renewal && (!payment || days <= 0)) throw new Error('续期需要新的已核款订单和有效天数。');
      await issue({
        payment,
        tier: renewal?.tier ?? tier,
        renew_license_id: renewal?.license_id,
        tenant_id: renewal?.tenant_id ?? undefined,
        owner_prefix: ownerPrefix,
        display_name: displayName || undefined,
        billing_email: billingEmail || undefined,
        seats: renewal?.seats ?? seats,
        days: days > 0 ? days : undefined,
        grace_days: Number(fd.get('grace_days')),
        order_ref: orderRef || undefined,
        note: note || undefined,
        count,
      });
    } catch (error) {
      setNotice('error', error instanceof Error ? error.message : '请检查核款信息。');
    }
  }

  async function issue(payload: Parameters<StudioConsolePorts['mint']>[0]): Promise<void> {
    if (busy || !overview || !canSign(overview) || ('afdian_order' in payload && !canLookup(overview))) return;
    const started = session;
    busy = true;
    lastMinted = [];
    notice = null;
    render();
    try {
      const result = await ports.mint(payload);
      if (started !== session) return;
      lastMinted = result.minted;
      renewal = null;
      filter = 'all';
      searchQuery = '';
      draft = null;
      orderNumber = '';
      notice = { tone: 'ok', text: `已签发 ${result.minted.length} 份授权。请通过已核实的原订单渠道交付。` };
      try { if (!acceptOverview(started, await ports.overview())) return; } catch (error) {
        if (handleFailure(started, error)) return;
        notice = { tone: 'error', text: '授权已签发，台账刷新失败。请保留本次授权，刷新后核对，勿重复发码。' };
      }
    } catch (error) {
      if (handleFailure(started, error)) return;
      notice = { tone: 'error', text: error instanceof Error ? error.message : '签发失败，请先查台账再重试。' };
    } finally {
      finishAction(started);
    }
  }

  async function handleToggleRevoke(licenseId: string, currentlyRevoked: boolean): Promise<void> {
    if (busy || !overview) return;
    const started = session;
    busy = true;
    render();
    try {
      const result = currentlyRevoked
        ? await ports.unrevoke(licenseId)
        : await ports.revoke(licenseId);
      if (!acceptOverview(started, result)) return;
      lastMinted = [];
      notice = {
        tone: 'ok',
        text: currentlyRevoked ? `已恢复授权 ${licenseId}` : `已吊销授权 ${licenseId}。离线客户需同步吊销列表，退款须在原渠道处理。`,
      };
    } catch (error: unknown) {
      if (handleFailure(started, error)) return;
      notice = {
        tone: 'error',
        text: error instanceof Error ? error.message : '操作失败',
      };
    } finally {
      finishAction(started);
    }
  }

  async function fulfill(record: IssuedLicenseRecord, action: Fulfillment): Promise<void> {
    if (busy || !overview) return;
    const started = session;
    busy = true;
    confirmation = null;
    notice = null;
    lastMinted = [];
    render();
    try {
      if (!acceptOverview(started, await ports.fulfill(record.license_id, action))) return;
      if (renewal?.license_id === record.license_id) renewal = null;
      notice = {tone:'ok', text: action === 'delivered'
        ? '已记录交付时间。买家可在设置中粘贴激活码。'
        : '已记录全额退款并吊销授权。请同步吊销列表和会员服务台账。'};
    } catch (error) {
      if (handleFailure(started, error)) return;
      notice = {tone:'error', text:error instanceof Error ? error.message : '记录失败。请刷新台账后核对。'};
    } finally {
      finishAction(started);
    }
  }

  function renderIssuerView(parent: HTMLElement): void {
    const data = overview;
    if (!data) return;

    // 1. KPI Strip
    const kpiRow = el('div', 'sc-kpi-grid');
    const kpis: Array<[string, string, string]> = [
      receipts(data.issued, 'CNY'), receipts(data.issued, 'USD'),
      ['有效授权', String(data.stats.active_pro + data.stats.active_lab + data.stats.active_enterprise),
        `Pro ${data.stats.active_pro} · Lab ${data.stats.active_lab} · 企业 ${data.stats.active_enterprise}`],
      ['累计签发 / 已吊销', `${data.stats.total_issued} / ${data.stats.revoked_count}`, '含试用与未售授权'],
    ];
    for (const [label, val, sub] of kpis) {
      const box = el('div', 'sc-kpi');
      box.append(el('span', 'sc-kpi-label', label), el('strong', 'sc-kpi-value', val), el('small', 'sc-kpi-sub', sub));
      kpiRow.append(box);
    }
    parent.append(kpiRow, el('p', 'sc-card-desc', '收款仅统计签发时经核实的订单。净收款已减确认的全额退款，不含税费。授权吊销与退款分别处理。'));

    // 2. Signing Key Vault Card
    const keyCard = el('section', 'sc-card sc-card--brass');
    const keyHead = el('div', 'sc-card-head');
    const keyCopy = el('div');
    keyCopy.append(
      el('h3', 'sc-card-title', 'Ed25519 商业发码密钥库'),
      el(
        'p',
        'sc-card-desc',
        data.issuer
          ? `当前签发密钥 ID：${data.issuer.key_id} · ${canSign(data) ? "本机签发检查通过" : "签发已暂停，请查看开售检查"}`
          : '首次使用请点右侧「一键初始化密钥」—— 零命令行，私钥仅存于本机 0600 权限文件。',
      ),
    );
    const keyActions = el('div', 'sc-btn-row');
    if (!data.issuer) {
      const initBtn = el('button', 'btn btn-primary', '一键初始化 Ed25519 签名密钥');
      initBtn.type = 'button';
      initBtn.disabled = busy || data.preflight?.auth_mode !== 'private' || data.preflight.issuer !== 'missing';
      initBtn.dataset.studioInitKey = 'true';
      initBtn.addEventListener('click', () => { void handleInitKey(false); });
      keyActions.append(initBtn);
    } else {
      const copyPub = el('button', 'btn btn-secondary btn-sm', '复制编译时公钥配置');
      copyPub.type = 'button';
      copyPub.addEventListener('click', () => {
        const envLine = `TOFU_DISTRIBUTION_PUBLIC_KEYS=${data.trusted_public_keys.join(',')}`;
        void copyText(envLine).then(copied);
      });
      const rotateBtn = el('button', 'btn btn-secondary btn-sm', '安全轮换密钥');
      rotateBtn.type = 'button';
      rotateBtn.disabled = busy;
      rotateBtn.addEventListener('click', () => {
        const warning = el('p', 'sc-card-desc',
          '轮换会替换当前私钥。请先加密备份 licensing 目录，并确认能用新旧公钥重新构建客户安装包。仅补登记公钥无需轮换。');
        const cancel = createButton({ label: '取消轮换', onClick: render }, doc);
        const confirm = createButton({ label: '已备份，确认轮换', onClick: () => { void handleInitKey(true); } }, doc);
        cancel.classList.add('btn', 'btn-secondary', 'btn-sm');
        confirm.classList.add('btn', 'btn-primary', 'btn-sm');
        keyActions.replaceChildren(warning, cancel, confirm);
        cancel.focus();
      });
      if (canSign(data)) keyActions.append(copyPub, rotateBtn);
      else if (data.preflight?.issuer === 'untrusted') {
        const restore = createButton({label:'重新登记当前公钥', disabled:busy, onClick:() => { void handleInitKey(false); }},doc);
        restore.classList.add('btn', 'btn-primary');
        keyActions.append(restore);
      }
    }
    keyHead.append(keyCopy, keyActions);
    keyCard.append(keyHead);
    if (canSign(data)) {
      const pubBox = el('code', 'sc-key-preview', `TOFU_DISTRIBUTION_PUBLIC_KEYS=${data.trusted_public_keys.join(',')}`);
      keyCard.append(pubBox);
    }
    parent.append(keyCard);

    if (renewal) {
      const banner = el('section', 'sc-card sc-card--brass');
      const cancel = el('button', 'btn btn-secondary btn-sm', '取消续期');
      cancel.type = 'button';
      cancel.disabled = busy;
      cancel.onclick = () => { renewal = null; draft = null; orderNumber = ''; render(); };
      banner.append(el('h3','sc-card-title','续期 · ' + (renewal.display_name || renewal.owner_user_id)),
        el('p','sc-card-desc',`原证书 ${renewal.license_id} · 原到期 ${fmtDate(renewal.expires_at)}。请先核实新订单是同一买家。续期从原到期时间和现在中较晚者起算，需交付新码。`), cancel);
      parent.append(banner);
    }
    const verify = el('form', 'sc-card');
    const order = createField({ label: '爱发电订单号', value: orderNumber, required: true }, doc);
    const number = order.control as HTMLInputElement;
    number.name = 'afdian_order';
    number.inputMode = 'numeric';
    number.pattern = '[0-9]+';
    number.required = true;
    number.classList.add('settings-input');
    const check = createButton({ label: busy ? '处理中…' : renewal ? '查单并续期 365 天' : '查单并签发 Pro 年卡', type: 'submit',
      variant: 'primary', disabled: busy || !canLookup(data) }, doc);
    check.classList.add('btn', 'btn-primary');
    check.dataset.verifyAfdian = 'true';
    const controls = el('div', 'sc-btn-row');
    controls.append(order.el, check);
    verify.append(el('h3', 'sc-card-title', '爱发电 · 核款发货'),
      el('p', 'sc-card-desc', `仅限已配置的 ¥${pro.earlyBirdCny} 早鸟年卡商品。核对成功后签发 1 份 365 天授权，请在原订单渠道回复买家。配置说明见部署手册。`), controls);
    verify.addEventListener('submit', event => {
      event.preventDefault();
      orderNumber = number.value.trim();
      void issue({ afdian_order: orderNumber, ...(renewal && {renew_license_id: renewal.license_id}) });
    });
    if (data.afdian_configured === false) {
      check.disabled = true;
      verify.append(el('p','sc-card-desc','尚未配置爱发电查单。请在签发机私有 payments.json 设置商户、凭据和商品 SKU，完成后刷新。'));
    }
    if (!renewal || (renewal.tier === 'pro' && renewal.seats === 1 && !renewal.tenant_id)) parent.append(verify);

    // Manual orders and unpaid inventory.
    const mintCard = el('section', 'sc-card');
    mintCard.append(
      el('h3', 'sc-card-title', '手动核款与试用'),
      el('p', 'sc-card-desc', '先在原渠道核实到账。试用或库存请留空币种、实收与成本，未记收款时填 0 天代表永久。新购从签发日计算。'),
    );

    const presetRow = el('div', 'sc-preset-grid');
    for (const preset of MINT_PRESETS) {
      const btn = el('button', 'sc-preset-btn');
      btn.type = 'button';
      btn.dataset.presetId = preset.id;
      btn.dataset.active = String(activePreset.id === preset.id);
      btn.append(el('strong', '', preset.label), el('span', '', preset.badge));
      btn.addEventListener('click', () => {
        draft = null;
        activePreset = preset;
        render();
      });
      presetRow.append(btn);
    }
    if (!renewal) mintCard.append(presetRow);

    const form = el('form', 'sc-mint-form');
    form.addEventListener('submit', e => {
      e.preventDefault();
      void handleMintSubmit(form);
    });

    const addField = (name: string, label: string, value: string, type = 'text', placeholder = '') => {
      const wrap = el('label', 'sc-field');
      wrap.append(el('span', 'sc-field-label', label));
      const input = el('input', 'settings-input');
      input.name = name;
      input.type = type;
      input.value = value;
      if (type === 'number') {
        input.required = true;
        input.min = name === 'days' || name === 'grace_days' ? '0' : '1';
        if (name === 'grace_days') input.max = '90';
        if (name === 'count') input.max = '100';
      }
      if (placeholder) input.placeholder = placeholder;
      wrap.append(input);
      return wrap;
    };

    const tierWrap = el('label', 'sc-field');
    tierWrap.append(el('span', 'sc-field-label', '版本档位'));
    const tierSelect = el('select', 'settings-input');
    tierSelect.name = 'tier';
    for (const [val, text] of [['pro', 'Studio Pro'], ['lab', 'Research Lab (课题组)'], ['enterprise', 'Enterprise (企业版)']]) {
      const opt = doc.createElement('option');
      opt.value = val;
      opt.textContent = text;
      opt.selected = activePreset.tier === val;
      tierSelect.append(opt);
    }
    tierWrap.append(tierSelect);

    const grid = el('div', 'sc-form-grid');
    grid.append(
      tierWrap,
      addField('display_name', '客户称呼 / 课题组名', '', 'text', '如：张同学 / 清华 NLP 组'),
      addField('billing_email', '客户邮箱（选填）', '', 'email', 'buyer@university.edu'),
      addField('order_ref', '订单号（微信/爱发电/Paddle）', '', 'text', '如：AFD-20261202-01'),
      addField('seats', '席位数', String(activePreset.seats), 'number'),
      addField('days', '有效天数（付费至少 1 天）', String(activePreset.days), 'number'),
      addField('grace_days', '到期后离线宽限天数', '0', 'number'),
      addField('count', '批量数量（1~100）', '1', 'number'),
      addField('owner_prefix', '标识前缀', activePreset.ownerPrefix, 'text'),
    );
    const currency = createField({ label: '已核实收款', choices: [
      { value: '', label: '未记收款' }, { value: 'CNY', label: 'CNY · 人民币' }, { value: 'USD', label: 'USD · 美元' },
    ] }, doc);
    currency.control.setAttribute('name', 'currency');
    currency.control.classList.add('settings-input');
    grid.append(currency.el, addField('amount', '实收金额', '', 'text', '如 199.00'),
      addField('cost', '直接成本（选填）', '', 'text', '含渠道费、交付工时等'));
    const noteInput = addField('note', '内部备注', activePreset.note, 'text', '如：早鸟第 1 批');
    noteInput.classList.add('sc-field--wide');
    grid.append(noteInput);

    const submitRow = el('div', 'sc-btn-row');
    const submitBtn = el('button', 'btn btn-primary', data.issuer ? renewal ? '人工核款并续期' : '立即签发离线授权码' : '请先在上方初始化密钥');
    submitBtn.type = 'submit';
    submitBtn.disabled = busy || !canSign(data);
    submitBtn.dataset.studioMintSubmit = 'true';
    submitRow.append(submitBtn);

    form.append(grid, submitRow);
    if (draft) for (const [name, value] of draft) {
      const field = form.elements.namedItem(name);
      if (field instanceof HTMLInputElement || field instanceof HTMLSelectElement) field.value = String(value);
    }
    if (renewal) {
      for (const [key, value] of Object.entries({tier:renewal.tier, seats:renewal.seats, count:1,
        owner_prefix:renewal.owner_user_id, display_name:renewal.display_name ?? '', billing_email:renewal.billing_email ?? ''})) {
        const control = form.elements.namedItem(key) as HTMLInputElement | HTMLSelectElement;
        control.value = String(value);
        control.disabled = true;
      }
      (form.elements.namedItem('days') as HTMLInputElement).min = '1';
    }
    mintCard.append(form);

    // Freshly minted delivery drawer
    if (lastMinted.length > 0) {
      const resultBox = el('div', 'sc-mint-result');
      const head = el('div', 'sc-card-head');
      head.append(el('strong', '', `刚签发的 ${lastMinted.length} 份授权码（即刻可交付客户）`));
      const actions = el('div', 'sc-btn-row');
      const first = lastMinted[0];
      const copyTok = el('button', 'btn btn-primary btn-sm', '复制授权码');
      copyTok.type = 'button';
      copyTok.addEventListener('click', () => {
        void copyText(lastMinted.map(m => m.token).join('\n')).then(copied);
      });
      const copyZh = el('button', 'btn btn-secondary btn-sm', '复制中文微信发货话术');
      copyZh.type = 'button';
      copyZh.addEventListener('click', () => {
        void copyText(buildCustomerDeliveryMessage(first, 'zh')).then(copied);
      });
      const copyEn = el('button', 'btn btn-secondary btn-sm', '复制英文邮件话术');
      copyEn.type = 'button';
      copyEn.addEventListener('click', () => {
        void copyText(buildCustomerDeliveryMessage(first, 'en')).then(copied);
      });
      const csvBtn = el('button', 'btn btn-secondary btn-sm', '导出 CSV 码池');
      csvBtn.type = 'button';
      csvBtn.addEventListener('click', () => downloadCsv(buildCsvExport(lastMinted), `tofu-licenses-${Date.now()}.csv`));
      actions.append(copyTok, copyZh, copyEn, csvBtn);
      head.append(actions);

      const preview = el('textarea', 'sc-token-preview');
      preview.readOnly = true;
      preview.rows = Math.min(6, Math.max(2, lastMinted.length));
      preview.value = lastMinted.map(m => m.token).join('\n');
      resultBox.append(head, preview);
      mintCard.append(resultBox);
    }
    parent.append(mintCard);

    renderLedger(parent, data);
  }

  function renderLedger(parent: HTMLElement, data: AdminOverview): void {
    const ledger = subscriptionLedger(data);
    const ledgerCard = el('section', 'sc-card');
    const ledgerHead = el('div', 'sc-card-head');
    ledgerHead.append(el('h3', 'sc-card-title', `已签发客户台账 (${data.issued.length})`));
    const ledgerTools = el('div', 'sc-btn-row');
    const search = el('input', 'settings-input');
    search.type = 'search';
    search.placeholder = '搜订单号、客户、邮箱、证书';
    search.value = searchQuery;

    const exportAllBtn = el('button', 'btn btn-secondary btn-sm', '导出全部授权码');
    exportAllBtn.type = 'button';
    exportAllBtn.disabled = data.issued.length === 0;
    exportAllBtn.addEventListener('click', () => downloadCsv(buildCsvExport(data.issued), 'tofu-all-issued-licenses.csv'));
    const sales = createButton({
      label: '导出核款 CSV', size: 'sm', disabled: !data.issued.some(record => record.payment),
      onClick: () => downloadCsv(buildSalesCsv(data.issued), 'tofu-receipts.csv'),
    }, doc);
    sales.classList.add('btn', 'btn-secondary', 'btn-sm');
    ledgerTools.append(search, sales, exportAllBtn);
    ledgerHead.append(ledgerTools);
    ledgerCard.append(ledgerHead);

    const choices = el('div', 'sc-btn-row');
    for (const [key, label] of Object.entries(filters) as [OrderFilter,string][]) {
      const button = el('button', 'btn btn-sm ' + (filter === key ? 'btn-primary' : 'btn-secondary'),
        label + ' ' + ledger.counts[key]);
      button.type = 'button';
      button.dataset.orderFilter = key;
      button.setAttribute('aria-pressed', String(filter === key));
      button.onclick = () => { filter = key; confirmation = null; render(); };
      choices.append(button);
    }
    const reload = el('button','btn btn-secondary btn-sm','刷新台账');
    reload.type = 'button';
    reload.disabled = busy;
    reload.onclick = () => { void recheck(); };
    choices.append(reload);
    ledgerCard.append(choices,el('p','sc-card-desc',
      '按签发机时间 ' + fmtDate(ledger.now) + ' 计算。先核实买家，再复制发货信息，通过原订单渠道交付。交付记录由商家确认，不能证明买家已激活。'));
    if (confirmation) {
      const {record, action} = confirmation;
      const panel = el('section','sc-card sc-card--brass');
      const confirm = el('button','btn btn-primary btn-sm',action === 'delivered' ? '确认已交付' : '确认已全额退款并吊销');
      confirm.type = 'button';
      confirm.dataset.confirmOrder = record.license_id;
      confirm.disabled = busy;
      confirm.onclick = () => { void fulfill(record, action); };
      const cancel = el('button','btn btn-secondary btn-sm','取消');
      cancel.type = 'button';
      cancel.onclick = () => {confirmation = null; render();};
      const actions = el('div', 'sc-btn-row');
      actions.append(confirm, cancel);
      panel.append(el('strong','',`订单 ${record.order_ref} · ${record.license_id}`), el('p','sc-card-desc',
        action === 'delivered' ? '请确认已通过原订单渠道把这份授权交给正确买家。此操作不会发送消息。'
          : '仅在支付平台已完成全额退款后确认。此操作不会划款，将永久吊销该授权。离线设备需同步吊销列表。'),actions);
      ledgerCard.append(panel);
    }
    const matches = el('div', '');
    ledgerCard.append(matches);
    const renderMatches = () => {
      matches.replaceChildren();
      const filtered = ledger.rows.filter(({record:item, state}) => {
        if (!state.matches[filter]) return false;
        if (!searchQuery) return true;
        return [item.license_id, item.display_name, item.billing_email, item.order_ref, item.note, item.tier]
          .filter(Boolean)
          .some(v => String(v).toLowerCase().includes(searchQuery));
      });

      if (!filtered.length) {
        const empty = !data.issued.length
          ? '还没有签发记录。请先在支付平台核实订单和买家，再到“发码”签发首份授权。'
          : filter === 'pending' && !searchQuery ? '当前没有待交付的授权。请另行核对平台新订单。'
          : '没有匹配记录，请调整筛选或搜索条件。';
        matches.append(el('p', 'sc-card-desc', empty));
      } else {
        const table = el('table', 'settings-table');
        const thead = doc.createElement('thead');
        thead.innerHTML = '<tr><th>订单与收款</th><th>客户与授权</th><th>有效期至</th><th>状态</th><th>操作</th></tr>';
        const tbody = doc.createElement('tbody');
        for (const {record:item, state} of filtered) {
          const tr = doc.createElement('tr');
          const td1 = doc.createElement('td');
          td1.append(el('strong', '', item.order_ref || '未关联订单'));
          if (item.payment) {
            const channel = item.payment_source === 'afdian' ? '爱发电' : '人工核款';
            td1.append(el('p', 'sc-card-desc', channel + ' · ' + money(item.payment.currency, BigInt(item.payment.amount_minor))));
          }
          const td2 = doc.createElement('td');
          td2.append(el('strong', '', item.display_name || item.owner_user_id));
          if (item.billing_email) td2.append(el('p', 'sc-card-desc', item.billing_email));
          const details = el('details', 'sc-card-desc');
          details.append(createDisclosureSummary(details.ownerDocument, item.tier.toUpperCase() + ' · ' + item.seats + ' 席'),
            el('code', '', item.license_id), el('p', 'sc-card-desc', '签发 ' + fmtDate(item.issued_at)));
          if (item.renewed_from) details.append(el('p', 'sc-card-desc', '续自 ' + item.renewed_from));
          td2.append(details);
          const td3 = doc.createElement('td');
          td3.append(el('span', '', fmtDate(item.expires_at)));
          if (state.remaining != null) td3.append(el('p', 'sc-card-desc', '剩余 ' + state.remaining + ' 天'));
          if (state.status === '宽限期') td3.append(el('p', 'sc-card-desc', '宽限至 ' + fmtDate(item.grace_until)));
          const td4 = doc.createElement('td');
          const badge = el('span', 'sc-badge ' + (state.active ? 'sc-badge--ok' : 'sc-badge--revoked'), state.label);
          td4.append(badge);
          for (const history of [item.delivered_at && '交付 ' + fmtDate(item.delivered_at),
            item.refunded_at && '退款 ' + fmtDate(item.refunded_at)]) {
            if (history) td4.append(el('p','sc-card-desc',history));
          }
          const td5 = doc.createElement('td');
          const rowBtns = el('div', 'sc-btn-row');
          const cpBtn = el('button', 'btn btn-secondary btn-sm', '复制码');
          cpBtn.type = 'button';
          cpBtn.addEventListener('click', () => {
            void copyText(item.token).then(copied);
          });
          const msgBtn = el('button', 'btn btn-secondary btn-sm', '发货话术');
          msgBtn.type = 'button';
          msgBtn.addEventListener('click', () => {
            void copyText(buildCustomerDeliveryMessage(item, 'zh')).then(copied);
          });
          const revBtn = el('button', 'btn btn-secondary btn-sm', item.revoked ? '恢复' : '吊销');
          revBtn.type = 'button';
          revBtn.disabled = busy;
          revBtn.dataset.studioRevokeId = item.license_id;
          revBtn.addEventListener('click', () => { void handleToggleRevoke(item.license_id, item.revoked); });
          cpBtn.disabled = msgBtn.disabled = busy || !state.active;
          if (state.active) {
            if (state.pending) msgBtn.className = 'btn btn-primary btn-sm';
            rowBtns.append(msgBtn, cpBtn);
          }

          const confirmAction = (action: Fulfillment, label: string) => {
            const button = el('button','btn btn-secondary btn-sm',label);
            button.dataset.orderAction = action;
            button.type = 'button';
            button.disabled = busy;
            button.onclick = () => {
              notice = null;
              confirmation = {record:item, action};
              render();
              parent.ownerDocument.querySelector<HTMLElement>('[data-confirm-order]')?.focus();
            };
            rowBtns.append(button);
          };
          if (state.pending) confirmAction('delivered','记录交付');
          if (state.canRenew) {
            const renew = el('button','btn btn-secondary btn-sm','续期');
            renew.type = 'button';
            renew.dataset.orderRenew = item.license_id;
            renew.disabled = busy;
            renew.onclick = () => {
              renewal = item; draft = null; orderNumber = ''; confirmation = null; notice = null;
              lastMinted = []; activeSubTab = 'issuer'; activePreset = MINT_PRESETS[0]; render();
              container.querySelector<HTMLElement>('[name=afdian_order], [name=order_ref]')?.focus();
            };
            rowBtns.append(renew);
          }
          if (!item.refunded_at) rowBtns.append(revBtn);
          else rowBtns.append(el('span', 'sc-card-desc', '已永久吊销'));
          if (state.canRefund) confirmAction('refunded','记录全额退款');
          td5.append(rowBtns);
          tr.append(td1, td2, td3, td4, td5);
          tbody.append(tr);
        }
        table.append(thead, tbody);
        matches.append(table);
      }
    };
    search.addEventListener('input', () => {
      searchQuery = search.value.trim().toLowerCase();
      renderMatches();
    });
    renderMatches();
    parent.append(ledgerCard);
  }

  function renderDeployView(parent: HTMLElement): void {
    const pubKeys = overview?.trusted_public_keys.join(',');

    const checkCard = el('section', 'sc-card sc-card--brass');
    checkCard.append(
      el('h3', 'sc-card-title', '个人版发布与首单检查'),
      el('p', 'sc-card-desc', '勾选进度仅保存在本机浏览器。收款与交付结果以平台和授权台账为准。'),
    );
    const list = el('div', 'sc-checklist');
    for (const step of LAUNCH_STEPS) {
      const row = el('label', 'sc-check-item');
      const cb = doc.createElement('input');
      cb.type = 'checkbox';
      cb.checked = Boolean(checklist[step.id]);
      cb.addEventListener('change', () => {
        checklist[step.id] = cb.checked;
        saveChecklist(checklist);
        render();
      });
      const copy = el('div');
      copy.append(el('strong', '', step.title), el('p', 'sc-card-desc', step.detail));
      row.append(cb, copy);
      list.append(row);
    }
    checkCard.append(list);
    parent.append(checkCard);

    if (!overview || !canSign(overview)) return;
    const envCard = el('section', 'sc-card');
    const envHead = el('div', 'sc-card-head');
    envHead.append(el('h3', 'sc-card-title', '受控服务器的运行时配置'));
    const envContent = [
      '# 仅用于商家管理的验签服务器。商业安装包需在构建时固定公钥。',
      '# 写入 deploy/.env 后运行 docker compose -f deploy/docker-compose.commercial.yml up -d',
      `TOFU_LICENSE_PUBLIC_KEYS=${pubKeys}`,
      'TOFU_DOMAIN=studio.yourdomain.com',
      'PORT=15000',
    ].join('\n');
    const copyEnvBtn = el('button', 'btn btn-primary btn-sm', '复制部署配置 .env');
    copyEnvBtn.type = 'button';
    copyEnvBtn.addEventListener('click', () => {
      void copyText(envContent).then(copied);
    });
    envHead.append(copyEnvBtn);
    const pre = el('pre', 'sc-code-block', envContent);
    envCard.append(envHead, pre);
    parent.append(envCard);
  }

  function render(): void {
    container.replaceChildren();
    if (!overview) {
      if (blocked) {
        const panel = el('section','sc-card');
        panel.append(el('h2','sc-title','ToFu Studio · 暂停签发'), el('p','sc-card-desc',blocked));
        const retry = createButton({label:'重新检查',disabled:busy,onClick:() => {void recheck();}},doc);
        retry.classList.add('btn','btn-secondary','btn-sm');
        panel.append(retry);
        container.append(panel);
      }
      return;
    }

    const wrap = el('div', 'sc-root');
    const header = el('div', 'sc-header');
    const titleWrap = el('div');
    titleWrap.append(
      el('span', 'sc-eyebrow', 'TOFU STUDIO · OWNER COMMERCIAL CONSOLE'),
      el('h2', 'sc-title', 'ToFu Studio 授权与收款管理'),
    );
    const tabs = el('div', 'sc-subtabs');
    for (const [id, label] of [['issuer', '发码'], ['orders', '订阅与交付 · ' + subscriptionLedger(overview).counts.pending + ' 待发'], ['deploy', '部署']] as const) {
      const btn = el('button', 'btn btn-sm', label);
      btn.type = 'button';
      btn.dataset.active = String(activeSubTab === id);
      btn.dataset.studioSubtab = id;
      btn.addEventListener('click', () => {
        confirmation = null;
        activeSubTab = id;
        render();
      });
      tabs.append(btn);
    }
    header.append(titleWrap, tabs);
    wrap.append(header);

    if (notice) {
      const banner = el('div', `sc-notice sc-notice--${notice.tone}`, notice.text);
      banner.setAttribute('role', 'status');
      wrap.append(banner);
    }

    addPreflight(wrap, overview, activeSubTab === 'deploy', () => { void recheck(); }, busy);
    if (activeSubTab === 'issuer') {
      renderIssuerView(wrap);
    } else if (activeSubTab === 'orders') {
      renderLedger(wrap, overview);
    } else {
      renderDeployView(wrap);
    }
    container.append(wrap);
  }

  function openOrders(): void {
    confirmation = null;
    activeSubTab = 'orders';
    render();
  }

  return { refresh, openOrders, expireSession };
}
