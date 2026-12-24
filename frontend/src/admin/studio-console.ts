/** Zero-code Commercial Operations & License Issuer Console for `/admin`.
 *
 * Talks exclusively to the pure-Rust `/api/v4/licensing/admin/*` and
 * `/api/v4/auth/*` endpoints on `tofu-front-host` (enforced fail-closed with
 * `admin` scope). Gives a solo founder a 100% graphical, click-only workflow:
 * one-click enable private issuer protection, initialize Ed25519 keys, copy
 * the raw public key into GitHub Actions web variables, quick-fill WeChat /
 * Alipay / MoR / Lab orders, copy bilingual delivery messages, export CSV
 * code pools & sales receipts, reconcile paid orders, and revoke/renew keys.
 */

import { accessHelp, addPreflight, canSign, canLookup, type IssuerPreflight } from './preflight';
import { filters, subscriptionLedger, type Fulfillment, type OrderFilter } from './subscriptions';
import { apiTransport, ApiError } from '../api/transport';

import { createButton, createDisclosureSummary, createField } from '../ui';
import offers from '../../../contracts/commercial_offers_v1.json';
import { copyTextToClipboard as copyText } from '../core/clipboard';
import { isRecord } from '../core/value-guards';
import { readBrowserStorageJson } from '../core/browser-storage';

const GITHUB_VARIABLES_URL = 'https://github.com/rangehow/ToFu/settings/variables/actions';
const GITHUB_DESKTOP_WORKFLOW_URL = 'https://github.com/rangehow/ToFu/actions/workflows/desktop.yml';
const GITHUB_RELEASES_NEW_URL = 'https://github.com/rangehow/ToFu/releases/new';

interface Payment {
  currency: 'CNY' | 'USD';
  amount_minor: number;
  cost_minor?: number;
}

export interface AuthModeStatus {
  mode?: 'open' | 'private' | 'multi-user' | string;
  env_locked?: boolean;
  owner_email?: string | null;
  owner_password_configured?: boolean;
  owner_password_invalid?: boolean;
  owner_setup_available?: boolean;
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
  authMode?(): Promise<AuthModeStatus>;
  setAuthMode?(mode: 'open' | 'private'): Promise<AuthModeStatus>;
  setOwnerCredentials?(payload: { email?: string; password: string }): Promise<AuthModeStatus>;
  login?(payload: { email: string; password: string }): Promise<unknown>;
  navigate?(url: string): void;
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

interface QuickOrderPreset {
  id: string;
  label: string;
  presetId: string;
  currency: '' | 'CNY' | 'USD';
  amount: string;
  orderPrefix: string;
  note: string;
}

const pro = offers.plans.find(p => p.tier === 'pro') ?? offers.plans[0];
const lab = offers.plans.find(p => p.tier === 'lab') ?? offers.plans[0];
const MINT_PRESETS: readonly MintPreset[] = pro && lab ? [
  {
    id: 'pro_earlybird',
    label: 'Pro 早鸟年卡',
    badge: `¥${pro.earlyBirdCny} / $${pro.earlyBirdUsd} · 365天`,
    tier: 'pro',
    seats: 1,
    days: 365,
    ownerPrefix: 'pro_earlybird',
    note: 'Early Bird Annual Pro',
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
] : [];

const QUICK_ORDERS: readonly QuickOrderPreset[] = pro && lab ? [
  {
    id: 'wx_early',
    label: `微信/支付宝 · ¥${pro.earlyBirdCny} 早鸟年卡`,
    presetId: 'pro_earlybird',
    currency: 'CNY',
    amount: `${pro.earlyBirdCny}.00`,
    orderPrefix: 'WX',
    note: '微信/支付宝直连 · 早鸟年卡',
  },
  {
    id: 'mor_early',
    label: `海外 MoR · $${pro.earlyBirdUsd} 早鸟年卡`,
    presetId: 'pro_earlybird',
    currency: 'USD',
    amount: `${pro.earlyBirdUsd}.00`,
    orderPrefix: 'MOR',
    note: 'Overseas MoR (Creem/Lemon Squeezy/Paddle)',
  },
  {
    id: 'wx_monthly',
    label: `微信/支付宝 · ¥${pro.priceCnyMonthly} 月卡`,
    presetId: 'pro_monthly',
    currency: 'CNY',
    amount: `${pro.priceCnyMonthly}.00`,
    orderPrefix: 'WX',
    note: '微信/支付宝直连 · 月卡',
  },
  {
    id: 'lab_trial',
    label: '课题组 · 14 天免费试用',
    presetId: 'lab_pilot',
    currency: '',
    amount: '',
    orderPrefix: '',
    note: '课题组 14 天免费试用',
  },
  {
    id: 'lab_paid',
    label: `高校课题组 · ¥${lab.priceCnyYearly.toLocaleString('en-US')} 年包`,
    presetId: 'lab_annual',
    currency: 'CNY',
    amount: `${lab.priceCnyYearly}.00`,
    orderPrefix: 'LAB',
    note: '高校课题组对公年包 (25 席)',
  },
] : [];

const LAUNCH_STEPS = [
  {
    id: 'key',
    title: '1. 在本页初始化密钥并备份',
    detail: '在「发码」页点「一键初始化 Ed25519 签名密钥」。完成后把电脑数据目录里的 licensing 文件夹加密存一份到网盘或 U 盘，切勿把私钥放进安装包或 GitHub。',
  },
  {
    id: 'github',
    title: '2. 把公钥粘贴进 GitHub 网页变量',
    detail: '点「复制公钥值」与「去 GitHub 粘贴公钥」，在 GitHub 仓库的 Actions Variables 里新建 TOFU_DISTRIBUTION_PUBLIC_KEYS。之后去 GitHub 网页触发打包或发新版本，全平台安装包自动变成需要授权码升级的商业版。',
  },
  {
    id: 'checkout',
    title: '3. 确定收款方式（无需爱发电）',
    detail: '国内个人前 50 单推荐直接微信/支付宝收款，0 抽成且方便做首次安装协助；海外美元单在网页注册 Creem / Lemon Squeezy / Paddle 创建商品即可自动报税开发票；高校课题组先发 14 天试用码再走对公开票。',
  },
  {
    id: 'delivery',
    title: '4. 收到付款后 1 键出码交付',
    detail: '核实收款到账后，在「发码」页点上方「一步填好常用订单」，填买家称呼并点签发，直接点「复制中文微信发货话术」或「复制英文邮件话术」发给买家，最后在台账点「记录交付」。',
  },
  {
    id: 'renewal',
    title: '5. 复盘首单与续费',
    detail: '定期点「导出核款 CSV」对账，跟踪安装耗时与复购意愿；买家续期时直接在原订单点「续期」，系统会自动顺延剩余天数。',
  },
] as const;

function makeOrderRef(prefix: string): string {
  const now = new Date();
  const pad = (n: number) => String(n).padStart(2, '0');
  const stamp = `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`;
  return `${prefix}-${stamp}`;
}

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
    authMode: () => apiTransport.request<AuthModeStatus>('/api/v4/auth/mode', {
      method: 'GET',
      onError: 'throw',
    }),
    setAuthMode: mode => apiTransport.request<AuthModeStatus>('/api/v4/auth/mode', {
      method: 'PUT',
      json: { mode },
      onError: 'throw',
    }),
    setOwnerCredentials: payload => apiTransport.request<AuthModeStatus>('/api/v4/auth/owner-credentials', {
      method: 'POST',
      json: payload,
      onError: 'throw',
    }),
    login: payload => apiTransport.request('/api/v4/users/login', {
      method: 'POST',
      json: payload,
      onError: 'throw',
    }),
    navigate: url => {
      window.location.assign(url);
    },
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
  return readBrowserStorageJson<Record<string, boolean>>(
    CHECKLIST_STORAGE_KEY,
    {},
    (v): v is Record<string, boolean> => isRecord(v),
  );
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
  let blockedCode = '';
  let authState: AuthModeStatus | null = null;
  let setupNotice: { tone: 'ok' | 'error'; text: string } | null = null;
  let setupBusy = false;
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
    void ports.authMode().then(state => {
      if (currentSession !== session || overview) return;
      authState = state;
      render();
    }).catch(() => {
      // Optional diagnostic only; keep the base blocked panel intact.
    });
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

  const expiredMessage = '访问已失效，请重新使用管理员凭据登录。';

  function expireSession(): void {
    blockConsole(expiredMessage, 'unauthorized');
  }

  function blockConsole(message: string, code = ''): void {
    session++;
    busy = false;
    setupBusy = false;
    blocked = message;
    blockedCode = code;
    authState = null;
    setupNotice = null;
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
      blockConsole('无法确认私有签发环境。请更新签发服务，在独立设备设置 TOFU_AUTH_MODE=private 后重新登录。', 'license_private_issuer_required');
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
      blockedCode = '';
      authState = null;
      setupNotice = null;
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
        blockedCode = 'unavailable';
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

  async function handleInlineLogin(form: HTMLFormElement): Promise<void> {
    if (setupBusy || !ports.login) return;
    const fd = new FormData(form);
    const email = String(fd.get('login_email') || '').trim();
    const password = String(fd.get('login_password') || '');
    if (!email || !password) {
      setupNotice = { tone: 'error', text: '请填写管理员邮箱和密码。' };
      render();
      return;
    }
    const started = session;
    const shouldSwitchPrivate = authState?.mode === 'open' && !authState.env_locked && Boolean(ports.setAuthMode);
    setupBusy = true;
    setupNotice = null;
    render();
    try {
      // Authenticate FIRST so the browser holds a real HttpOnly session cookie
      // (via_open_mode = false) before switching open -> private, preventing lockouts
      // and eliminating any /admin <-> /login redirect bounce.
      await ports.login({ email, password });
      if (started !== session) return;
      if (shouldSwitchPrivate && ports.setAuthMode) {
        await ports.setAuthMode('private');
        if (started !== session) return;
      }
      setupBusy = false;
      const unlocked = await refresh();
      if (unlocked) return;
      if (started === session && !overview) {
        setupNotice = {
          tone: 'error',
          text: '账号已登录，但签发台仍受环境模式限制。请确认未设置 TOFU_AUTH_MODE=open 环境变量后重试。',
        };
        render();
      }
    } catch (error) {
      if (started !== session) return;
      setupBusy = false;
      setupNotice = {
        tone: 'error',
        text: error instanceof Error && error.message ? error.message : '登录失败，请检查管理员邮箱和密码。',
      };
      render();
    }
  }

  async function handleSaveCredentials(form: HTMLFormElement, thenEnablePrivate: boolean): Promise<void> {
    if (setupBusy || !ports.setOwnerCredentials) return;
    const fd = new FormData(form);
    const email = String(fd.get('owner_email') || '').trim();
    const password = String(fd.get('owner_password') || '');
    const confirm = String(fd.get('owner_confirm') || '');
    if (!email || !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email)) {
      setupNotice = { tone: 'error', text: '请填写有效的管理员邮箱。' };
      render();
      return;
    }
    if (password.length < 8) {
      setupNotice = { tone: 'error', text: '密码至少需要 8 位字符。' };
      render();
      return;
    }
    if (password !== confirm) {
      setupNotice = { tone: 'error', text: '两次输入的密码不一致。' };
      render();
      return;
    }
    const started = session;
    setupBusy = true;
    setupNotice = null;
    render();
    try {
      const updated = await ports.setOwnerCredentials({ email, password });
      if (started !== session) return;
      authState = { ...(authState ?? {}), ...updated, owner_email: updated.owner_email ?? email, owner_password_configured: true, owner_password_invalid: false };
      if (thenEnablePrivate) {
        if (ports.login) {
          await ports.login({ email, password });
          if (started !== session) return;
        }
        if (ports.setAuthMode) {
          await ports.setAuthMode('private');
          if (started !== session) return;
        }
        setupBusy = false;
        if (ports.login) {
          await refresh();
        } else {
          goToLogin();
        }
        return;
      }
      setupNotice = { tone: 'ok', text: `已保存管理员密码（${email}）。现在可以在上方直接输入该密码登录进入签发台。` };
    } catch (error) {
      if (started !== session) return;
      setupNotice = {
        tone: 'error',
        text: error instanceof Error && error.message ? error.message : '保存管理员密码失败。',
      };
    } finally {
      if (started === session) {
        setupBusy = false;
        render();
      }
    }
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
          ? `已轮换签名密钥（${key.key_id}）。请把最新公钥列表重新粘贴到 GitHub 变量并打包。`
          : `已生成并登记 Ed25519 公钥（${key.key_id}）。现在可以直接发码，并把公钥粘进 GitHub 变量发布商业包。`,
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
      notice = { tone: 'ok', text: `已签发 ${result.minted.length} 份授权。直接点下方「复制中文微信发货话术」或「复制英文邮件话术」发给买家即可。` };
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

  function renderBlockedPanel(): void {
    const panel = el('section', 'sc-card sc-card--brass');
    const isPrivateNeeded = blockedCode === 'license_private_issuer_required';
    const isUnauthorized = blockedCode === 'unauthorized';
    const authCanSignIn = (isPrivateNeeded || isUnauthorized) && Boolean(ports.login);
    const isOpenUnlockable = isPrivateNeeded && authState?.mode === 'open' && !authState.env_locked;
    const needsSetup = isOpenUnlockable && (!authState?.owner_password_configured || authState.owner_password_invalid);
    const canInlineLogin = authCanSignIn && !needsSetup && !(isPrivateNeeded && authState?.env_locked && authState.mode === 'open');

    panel.append(
      el('span', 'sc-eyebrow', 'TOFU STUDIO · 商业发码与收款控制台'),
      el('h2', 'sc-title', canInlineLogin || needsSetup ? '管理员登录 · 进入签发台' : 'ToFu Studio · 暂停签发'),
      el('p', 'sc-card-desc', blocked),
    );

    if (setupNotice) {
      const banner = el('div', `sc-notice sc-notice--${setupNotice.tone}`, setupNotice.text);
      banner.setAttribute('role', 'status');
      panel.append(banner);
    }

    const buildCredForm = (submitLabel: string, thenEnablePrivate: boolean) => {
      const form = el('form', 'sc-setup-form');
      const addInput = (name: string, label: string, type: string, value = '', placeholder = '') => {
        const wrap = el('label', 'sc-field');
        wrap.append(el('span', 'sc-field-label', label));
        const input = el('input', 'settings-input');
        input.name = name;
        input.type = type;
        input.value = value;
        input.placeholder = placeholder;
        input.required = true;
        wrap.append(input);
        return wrap;
      };
      form.append(
        addInput('owner_email', '管理员邮箱', 'email', authState?.owner_email || '', 'you@example.com'),
        addInput('owner_password', '管理员密码（至少 8 位）', 'password', '', '输入新密码'),
        addInput('owner_confirm', '确认密码', 'password', '', '再次输入密码'),
      );
      const row = el('div', 'sc-btn-row');
      const saveBtn = el('button', 'btn btn-primary', setupBusy ? '处理中…' : submitLabel);
      saveBtn.type = 'submit';
      saveBtn.disabled = setupBusy;
      saveBtn.dataset.studioSaveCredentials = 'true';
      row.append(saveBtn);
      form.append(row);
      form.addEventListener('submit', event => {
        event.preventDefault();
        void handleSaveCredentials(form, thenEnablePrivate);
      });
      return form;
    };

    if (canInlineLogin) {
      const loginForm = el('form', 'sc-setup-form');
      const emailWrap = el('label', 'sc-field');
      emailWrap.append(el('span', 'sc-field-label', '管理员邮箱'));
      const emailInput = el('input', 'settings-input');
      emailInput.name = 'login_email';
      emailInput.type = 'email';
      emailInput.autocomplete = 'username';
      emailInput.value = authState?.owner_email || '';
      emailInput.placeholder = 'you@example.com';
      emailInput.required = true;
      emailWrap.append(emailInput);

      const pwWrap = el('label', 'sc-field');
      pwWrap.append(el('span', 'sc-field-label', '管理员密码'));
      const pwInput = el('input', 'settings-input');
      pwInput.name = 'login_password';
      pwInput.type = 'password';
      pwInput.autocomplete = 'current-password';
      pwInput.placeholder = '输入管理员密码';
      pwInput.required = true;
      pwWrap.append(pwInput);

      const submitLabel = isOpenUnlockable ? '登录并开启私有签发台' : '登录进入签发台';
      const btnRow = el('div', 'sc-btn-row');
      const submitBtn = el('button', 'btn btn-primary', setupBusy ? '登录中…' : submitLabel);
      submitBtn.type = 'submit';
      submitBtn.disabled = setupBusy;
      submitBtn.dataset.studioInlineLogin = 'true';
      const retry = createButton({ label: '重新检查', disabled: busy || setupBusy, onClick: () => { void recheck(); } }, doc);
      retry.classList.add('btn', 'btn-secondary', 'btn-sm');
      btnRow.append(submitBtn, retry);

      loginForm.append(emailWrap, pwWrap, btnRow);
      loginForm.addEventListener('submit', event => {
        event.preventDefault();
        void handleInlineLogin(loginForm);
      });
      panel.append(loginForm);
    } else {
      const actionRow = el('div', 'sc-btn-row');
      if (isUnauthorized) {
        const loginBtn = el('button', 'btn btn-primary', '前往登录管理员账号');
        loginBtn.type = 'button';
        loginBtn.disabled = busy;
        loginBtn.dataset.studioGoLogin = 'true';
        loginBtn.addEventListener('click', goToLogin);
        actionRow.append(loginBtn);
      }
      const retry = createButton({ label: '重新检查', disabled: busy || setupBusy, onClick: () => { void recheck(); } }, doc);
      retry.classList.add('btn', 'btn-secondary', 'btn-sm');
      actionRow.append(retry);
      panel.append(actionRow);
    }

    if (isOpenUnlockable && ports.setOwnerCredentials) {
      if (needsSetup) {
        panel.append(
          el('p', 'sc-card-desc', '请先设置一个本机管理员邮箱与密码，保存后会自动登录并开启签发台：'),
          buildCredForm('保存密码并进入签发台', true),
        );
      } else {
        const resetFold = el('details', 'sc-fold');
        resetFold.append(
          createDisclosureSummary(doc, '忘记管理员密码？点这里直接重设密码'),
          buildCredForm('重设管理员密码', false),
        );
        panel.append(resetFold);
      }
    }

    container.append(panel);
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
      el('h3', 'sc-card-title', '第 1 步 · Ed25519 商业发码密钥库'),
      el(
        'p',
        'sc-card-desc',
        data.issuer
          ? `当前签发密钥 ID：${data.issuer.key_id} · ${canSign(data) ? '本机签发检查通过 · 粘进 GitHub 变量后即可自动打商业安装包' : '签发已暂停，请查看开售检查'}`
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
      const rawPubKeys = data.trusted_public_keys.join(',');
      const copyRawPub = el('button', 'btn btn-primary btn-sm', '复制公钥值（粘贴到 GitHub）');
      copyRawPub.type = 'button';
      copyRawPub.dataset.copyRawPubkey = 'true';
      copyRawPub.addEventListener('click', () => {
        void copyText(rawPubKeys).then(ok => setNotice(ok ? 'ok' : 'error', ok ? '已复制纯公钥值，可直接粘贴到 GitHub 仓库变量的 Value 框。' : '剪贴板不可用，请手动复制。'));
      });
      const copyVarName = el('button', 'btn btn-secondary btn-sm', '复制变量名');
      copyVarName.type = 'button';
      copyVarName.dataset.copyVarName = 'true';
      copyVarName.addEventListener('click', () => {
        void copyText('TOFU_DISTRIBUTION_PUBLIC_KEYS').then(ok => setNotice(ok ? 'ok' : 'error', ok ? '已复制变量名 TOFU_DISTRIBUTION_PUBLIC_KEYS。' : '剪贴板不可用，请手动复制。'));
      });
      const openGitHub = externalLink(GITHUB_VARIABLES_URL, '去 GitHub 粘贴公钥 ↗');
      const copyPub = el('button', 'btn btn-secondary btn-sm', '复制完整环境变量');
      copyPub.type = 'button';
      copyPub.addEventListener('click', () => {
        void copyText(`TOFU_DISTRIBUTION_PUBLIC_KEYS=${rawPubKeys}`).then(copied);
      });
      const rotateBtn = el('button', 'btn btn-secondary btn-sm', '安全轮换密钥');
      rotateBtn.type = 'button';
      rotateBtn.disabled = busy;
      rotateBtn.addEventListener('click', () => {
        const warning = el('p', 'sc-card-desc',
          '轮换会替换当前私钥。请先加密备份 licensing 目录，并确认能把最新公钥更新到 GitHub 变量后重新打包。仅补登记公钥无需轮换。');
        const cancel = createButton({ label: '取消轮换', onClick: render }, doc);
        const confirm = createButton({ label: '已备份，确认轮换', onClick: () => { void handleInitKey(true); } }, doc);
        cancel.classList.add('btn', 'btn-secondary', 'btn-sm');
        confirm.classList.add('btn', 'btn-primary', 'btn-sm');
        keyActions.replaceChildren(warning, cancel, confirm);
        cancel.focus();
      });
      if (canSign(data)) keyActions.append(copyRawPub, copyVarName, openGitHub, copyPub, rotateBtn);
      else if (data.preflight?.issuer === 'untrusted') {
        const restore = createButton({label:'重新登记当前公钥', disabled:busy, onClick:() => { void handleInitKey(false); }}, doc);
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
      banner.append(el('h3', 'sc-card-title', '续期 · ' + (renewal.display_name || renewal.owner_user_id)),
        el('p', 'sc-card-desc', `原证书 ${renewal.license_id} · 原到期 ${fmtDate(renewal.expires_at)}。请先核实新订单是同一买家。续期从原到期时间和现在中较晚者起算，需交付新码。`), cancel);
      parent.append(banner);
    }

    // 3. Primary Mint Card (WeChat / Alipay / Overseas MoR / Lab / Trial — front and center!)
    const mintCard = el('section', 'sc-card');
    mintCard.append(
      el('h3', 'sc-card-title', '第 2 步 · 签发离线授权码（微信 / 支付宝 / 海外 MoR / 课题组）'),
      el('p', 'sc-card-desc', '先在收款端核实到账，再点下方快捷按钮一键填好方案与金额，签发后直接点「复制中文/英文发货话术」发给买家。试用或库存请留空收款金额。'),
    );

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
      addField('order_ref', '订单号（微信/支付宝/Creem/LS/Paddle）', '', 'text', '点上方快捷按钮自动生成，或贴平台订单号'),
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
    const noteInput = addField('note', '内部备注', activePreset.note, 'text', '如：微信直连第 1 单');
    noteInput.classList.add('sc-field--wide');
    grid.append(noteInput);

    if (!renewal) {
      const quickBar = el('div', 'sc-quick-fill');
      quickBar.append(el('span', 'sc-quick-label', '一步填好常用订单：'));
      for (const q of QUICK_ORDERS) {
        const qBtn = el('button', 'btn btn-secondary btn-sm', q.label);
        qBtn.type = 'button';
        qBtn.dataset.quickOrder = q.id;
        qBtn.addEventListener('click', () => {
          const targetPreset = MINT_PRESETS.find(p => p.id === q.presetId) ?? MINT_PRESETS[0];
          activePreset = targetPreset;
          const nextDraft = new FormData();
          nextDraft.set('tier', targetPreset.tier);
          nextDraft.set('seats', String(targetPreset.seats));
          nextDraft.set('days', String(targetPreset.days));
          nextDraft.set('grace_days', '0');
          nextDraft.set('count', '1');
          nextDraft.set('owner_prefix', targetPreset.ownerPrefix);
          nextDraft.set('currency', q.currency);
          nextDraft.set('amount', q.amount);
          nextDraft.set('cost', '');
          nextDraft.set('order_ref', q.orderPrefix ? makeOrderRef(q.orderPrefix) : '');
          nextDraft.set('note', q.note);
          const nameEl = form.elements.namedItem('display_name');
          const emailEl = form.elements.namedItem('billing_email');
          if (nameEl instanceof HTMLInputElement && nameEl.value) nextDraft.set('display_name', nameEl.value);
          if (emailEl instanceof HTMLInputElement && emailEl.value) nextDraft.set('billing_email', emailEl.value);
          draft = nextDraft;
          render();
        });
        quickBar.append(qBtn);
      }
      mintCard.append(quickBar);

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
      mintCard.append(presetRow);
    }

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
      const copyZh = el('button', 'btn btn-primary btn-sm', '复制中文微信发货话术');
      copyZh.type = 'button';
      copyZh.addEventListener('click', () => {
        void copyText(buildCustomerDeliveryMessage(first, 'zh')).then(copied);
      });
      const copyEn = el('button', 'btn btn-secondary btn-sm', '复制英文邮件话术');
      copyEn.type = 'button';
      copyEn.addEventListener('click', () => {
        void copyText(buildCustomerDeliveryMessage(first, 'en')).then(copied);
      });
      const copyTok = el('button', 'btn btn-secondary btn-sm', '仅复制授权码');
      copyTok.type = 'button';
      copyTok.addEventListener('click', () => {
        void copyText(lastMinted.map(m => m.token).join('\n')).then(copied);
      });
      const csvBtn = el('button', 'btn btn-secondary btn-sm', '导出 CSV 码池');
      csvBtn.type = 'button';
      csvBtn.addEventListener('click', () => downloadCsv(buildCsvExport(lastMinted), `tofu-licenses-${Date.now()}.csv`));
      actions.append(copyZh, copyEn, copyTok, csvBtn);
      head.append(actions);

      const preview = el('textarea', 'sc-token-preview');
      preview.readOnly = true;
      preview.rows = Math.min(6, Math.max(2, lastMinted.length));
      preview.value = lastMinted.map(m => m.token).join('\n');
      resultBox.append(head, preview);
      mintCard.append(resultBox);
    }
    parent.append(mintCard);

    // 4. Optional legacy Afdian lookup folded neatly so it never clutters non-Afdian operators
    if (!renewal || (renewal.tier === 'pro' && renewal.seats === 1 && !renewal.tenant_id)) {
      const afdianFold = el('details', 'sc-fold');
      if (data.afdian_configured) afdianFold.open = true;
      afdianFold.append(createDisclosureSummary(doc, '其他渠道 · 爱发电历史订单查单（可选，不用爱发电可忽略）'));
      const verify = el('form', '');
      const order = createField({ label: '爱发电订单号', value: orderNumber, required: true }, doc);
      const number = order.control as HTMLInputElement;
      number.name = 'afdian_order';
      number.inputMode = 'numeric';
      number.pattern = '[0-9]+';
      number.required = true;
      number.classList.add('settings-input');
      const check = createButton({
        label: busy ? '处理中…' : renewal ? '查单并续期 365 天' : '查单并签发 Pro 年卡',
        type: 'submit',
        variant: 'primary',
        disabled: busy || !canLookup(data),
      }, doc);
      check.classList.add('btn', 'btn-primary');
      check.dataset.verifyAfdian = 'true';
      const controls = el('div', 'sc-btn-row');
      controls.append(order.el, check);
      verify.append(
        el('p', 'sc-card-desc', `仅限历史已配置的 ¥${pro.earlyBirdCny} 早鸟年卡商品。核对成功后签发 1 份 365 天授权，请在原订单渠道回复买家。`),
        controls,
      );
      verify.addEventListener('submit', event => {
        event.preventDefault();
        orderNumber = number.value.trim();
        void issue({ afdian_order: orderNumber, ...(renewal && {renew_license_id: renewal.license_id}) });
      });
      if (data.afdian_configured === false) {
        check.disabled = true;
        verify.append(el('p', 'sc-card-desc', '当前未启用爱发电查单，不影响上方微信/支付宝/海外 MoR 正常发码。'));
      }
      afdianFold.append(verify);
      parent.append(afdianFold);
    }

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
          ? '还没有签发记录。请先在收款端核实订单和买家，再到「发码」签发首份授权。'
          : filter === 'pending' && !searchQuery ? '当前没有待交付的授权。请另行核对新订单。'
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
              container.querySelector<HTMLElement>('[name=order_ref], [name=afdian_order]')?.focus();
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
    const pubKeys = overview?.trusted_public_keys.join(',') ?? '';

    // 1. Pure-browser 3-step commercial release guide (zero terminal!)
    const guiCard = el('section', 'sc-card sc-card--brass');
    guiCard.append(
      el('h3', 'sc-card-title', '纯网页 3 步发布商业安装包（零代码、零命令行）'),
      el('p', 'sc-card-desc', '全流程在浏览器里点按钮完成。只有公钥会放进 GitHub，私钥永远只留在你本机电脑。'),
    );
    const steps = el('ol', 'sc-guide-steps');
    for (const text of [
      '在「发码」页点「一键初始化 Ed25519 签名密钥」（若上方开售检查「签发密钥 · 通过」则已完成）。',
      '点下方「打开 GitHub 变量设置页 ↗」→ 点绿色按钮 New repository variable → Name 填 TOFU_DISTRIBUTION_PUBLIC_KEYS，Value 粘贴「复制公钥值」→ 点 Add variable。',
      '点下方「打开桌面端打包页 ↗」点 Run workflow（或在 Releases 页面发布新版本 tag），等绿灯后发出去的 Windows / macOS / Linux 安装包就自动开启凭证校验。',
    ]) {
      steps.append(el('li', '', text));
    }
    const guiBtns = el('div', 'sc-btn-row');
    if (overview && canSign(overview)) {
      const cpRaw = el('button', 'btn btn-primary btn-sm', '复制公钥值');
      cpRaw.type = 'button';
      cpRaw.addEventListener('click', () => {
        void copyText(pubKeys).then(ok => setNotice(ok ? 'ok' : 'error', ok ? '已复制公钥值，请直接贴进 GitHub 变量的 Value 框。' : '剪贴板不可用，请手动复制。'));
      });
      const cpName = el('button', 'btn btn-secondary btn-sm', '复制变量名');
      cpName.type = 'button';
      cpName.addEventListener('click', () => {
        void copyText('TOFU_DISTRIBUTION_PUBLIC_KEYS').then(copied);
      });
      guiBtns.append(cpRaw, cpName);
    }
    guiBtns.append(
      externalLink(GITHUB_VARIABLES_URL, '打开 GitHub 变量设置页 ↗'),
      externalLink(GITHUB_DESKTOP_WORKFLOW_URL, '打开桌面端打包页 ↗'),
      externalLink(GITHUB_RELEASES_NEW_URL, '去 GitHub 发新版本 ↗'),
    );
    guiCard.append(steps, guiBtns);
    parent.append(guiCard);

    // 2. Launch checklist
    const checkCard = el('section', 'sc-card');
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
    const envFold = el('details', 'sc-fold');
    envFold.append(createDisclosureSummary(doc, '高级：自建受控验签服务器 Docker .env 配置'));
    const envHead = el('div', 'sc-card-head');
    envHead.append(el('p', 'sc-card-desc', '仅当你自己部署在线会员服务服务器时需要；分发桌面商业安装包不需要此项。'));
    const envContent = [
      '# 仅用于商家管理的验签服务器。商业安装包需在构建时固定公钥。',
      '# 写入 deploy/.env 后运行 docker compose -f deploy/docker-compose.commercial.yml up -d',
      `TOFU_LICENSE_PUBLIC_KEYS=${pubKeys}`,
      'TOFU_DOMAIN=studio.yourdomain.com',
      'PORT=15000',
    ].join('\n');
    const copyEnvBtn = el('button', 'btn btn-secondary btn-sm', '复制部署配置 .env');
    copyEnvBtn.type = 'button';
    copyEnvBtn.addEventListener('click', () => {
      void copyText(envContent).then(copied);
    });
    envHead.append(copyEnvBtn);
    const pre = el('pre', 'sc-code-block', envContent);
    envFold.append(envHead, pre);
    parent.append(envFold);

    if (ports.setAuthMode) {
      const modeFold = el('details', 'sc-fold');
      modeFold.append(createDisclosureSummary(doc, '高级：切换回本机免密开放模式'));
      modeFold.append(el('p', 'sc-card-desc', '切回开放模式后，本机打开 ToFu 不再需要密码，但发码台会自动锁定保护。随时可在签发台重新登录开启。'));
      const backBtn = el('button', 'btn btn-secondary btn-sm', '切回本机免密开放模式');
      backBtn.type = 'button';
      backBtn.disabled = busy;
      backBtn.dataset.studioSwitchOpen = 'true';
      backBtn.addEventListener('click', () => {
        void ports.setAuthMode?.('open').then(() => refresh()).catch(err => {
          setNotice('error', err instanceof Error ? err.message : '切换失败');
        });
      });
      modeFold.append(backBtn);
      parent.append(modeFold);
    }
  }

  function render(): void {
    container.replaceChildren();
    if (!overview) {
      if (blocked) renderBlockedPanel();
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
    for (const [id, label] of [['issuer', '发码'], ['orders', '订阅与交付 · ' + subscriptionLedger(overview).counts.pending + ' 待发'], ['deploy', '发布与部署']] as const) {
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
