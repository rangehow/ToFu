/** Executive Commercial Operations & License Command Center for `/admin`.
 *
 * Talks exclusively to the pure-Rust `/api/v4/licensing/admin/*` and
 * `/api/v4/auth/*` endpoints on `tofu-front-host` (enforced fail-closed with
 * `admin` scope). Gives a solo founder a 100% graphical, intelligent command
 * center: executive KPIs with sparklines, smart operational radar (pending
 * deliveries, 30-day renewals, active trials, win-back alerts), interactive
 * SVG revenue/tier/channel charts, smart order-text auto-parser, live metallic
 * license pass preview, Customer 360° CRM, offline Token Inspector, slide-over
 * order/customer drawers, and 3-step pure-browser GitHub release guide.
 */

import { accessHelp, addPreflight, canSign, canLookup, isAuthorizedIssuerMode, type IssuerPreflight } from './preflight';
import { filters, subscriptionLedger, type Fulfillment, type LedgerRow, type OrderFilter } from './subscriptions';
import {
  buildCustomerProfiles,
  buildRenewalReminderMessage,
  buildSmartInsights,
  buildSparklineValues,
  buildTrendSeries,
  buildTrialConversionMessage,
  computeFinancialSummary,
  decodeLicenseToken,
  formatMoney,
  inferChannel,
  parseSmartOrderText,
  type CustomerLifecycle,
  type CustomerProfile,
  type TrendMetric,
  type TrendRange,
} from './analytics';
import { createDonutChart, createSparklineSvg, createTrendChart } from './charts';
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
    id: 'pro_annual',
    label: 'Pro 标准年卡',
    badge: `¥${pro.priceCnyYearly} / $${pro.priceUsdYearly} · 365天`,
    tier: 'pro',
    seats: 1,
    days: 365,
    ownerPrefix: 'pro_annual',
    note: 'Annual Pro',
  },
  {
    id: 'pro_student',
    label: 'Pro 学生年卡',
    badge: `¥${offers.studentCny} · 需核验资格`,
    tier: 'pro',
    seats: 1,
    days: 365,
    ownerPrefix: 'pro_student',
    note: 'Student Pro',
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
    id: 'department',
    label: '院系年包',
    badge: `¥${offers.lab.departmentAnnual.CNY} / $${offers.lab.departmentAnnual.USD} · ${offers.lab.departmentSeats}席`,
    tier: 'lab',
    seats: offers.lab.departmentSeats,
    days: 365,
    ownerPrefix: 'department',
    note: 'Department Annual',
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
    title: '1. 在本页初始化密钥并加密备份',
    detail: '点「一键初始化 Ed25519 签名密钥」。完成后把数据目录里的 licensing 文件夹加密存一份到网盘或 U 盘，切勿把私钥放进安装包或 GitHub。',
  },
  {
    id: 'github',
    title: '2. 把公钥粘贴进 GitHub 网页变量',
    detail: '点「复制公钥值」与「打开 GitHub 变量设置页」，在 Actions Variables 新建 TOFU_DISTRIBUTION_PUBLIC_KEYS。之后网页触发打包或发新版本，全平台安装包自动开启商业验签。',
  },
  {
    id: 'checkout',
    title: '3. 确定收款方式（无需爱发电）',
    detail: '国内个人前 50 单推荐直接微信/支付宝收款，0 抽成且方便首次协助；海外美元单在网页注册 Creem / Lemon Squeezy / Paddle 自动报税开票；高校课题组先发 14 天试用再走对公。',
  },
  {
    id: 'delivery',
    title: '4. 收到付款后 3 秒智能出码交付',
    detail: '直接把微信/邮件收款文字粘进「✨ 智能识别订单信息」自动填表，点签发后一键复制中文/英文发货话术发给买家，再点「记录交付」。',
  },
  {
    id: 'renewal',
    title: '5. 跟踪到期雷达与客户续费',
    detail: '每天看一眼顶部「智能经营雷达」，提前 30 天给即将到期客户发续费提醒、回访 14 天试用课题组，定期导出核款 CSV 精确对账。',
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
      method: 'POST',
      json: { license_id: licenseId, action },
      onError: 'throw',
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

function fmtDateDay(ts?: number | null): string {
  if (!ts) return '永久有效';
  try {
    return new Date(ts * 1000).toISOString().slice(0, 10);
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

type SubTab = 'issuer' | 'orders' | 'customers' | 'inspector' | 'deploy';
type SortMode = 'newest' | 'expiring' | 'amount';
type OutreachKind = 'delivery_zh' | 'delivery_en' | 'renewal_zh' | 'renewal_en' | 'trial_zh';
type CustomerSegment = 'all' | 'pending' | 'expiring_soon' | 'active' | 'trial' | 'lapsed';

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
  let activeSubTab: SubTab = 'issuer';
  let renewal: IssuedLicenseRecord | null = null;
  let filter: OrderFilter = 'all';
  let sortMode: SortMode = 'newest';
  let trendRange: TrendRange = '30d';
  let trendMetric: TrendMetric = 'cny';
  let customerSegment: CustomerSegment = 'all';
  let customerSearch = '';
  let inspectorInput = '';
  let drawerOrderId: string | null = null;
  let drawerCustomerId: string | null = null;
  let drawerOutreach: OutreachKind = 'delivery_zh';
  let smartPasteFeedback = '';
  let confirmation: { record: IssuedLicenseRecord; action: Fulfillment } | null = null;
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
    setNotice(ok ? 'ok' : 'error', ok ? '已复制到剪贴板。' : '剪贴板不可用，请手动复制。');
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
    drawerOrderId = null;
    drawerCustomerId = null;
    smartPasteFeedback = '';
    draft = renewal = notice = null;
    searchQuery = orderNumber = customerSearch = inspectorInput = '';
    render();
  }

  function finishAction(started: number): void {
    if (started !== session) return;
    busy = false;
    render();
  }

  function acceptOverview(started: number, next: AdminOverview): boolean {
    if (started !== session) return false;
    if (!isAuthorizedIssuerMode(next.preflight?.auth_mode)) {
      blockConsole('无法确认签发环境。请更新签发服务，在个人 open 或 private 模式的本机管理台访问。', 'license_private_issuer_required');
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
        notice = { tone: 'error', text: '刷新失败，已暂停发码。请检查服务和 licensing 目录后重试。' };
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
      authState = {
        ...(authState ?? {}),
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
      setupBusy = false;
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
    if (busy || !overview || !isAuthorizedIssuerMode(overview.preflight?.auth_mode) || (rotate && !canSign(overview))) return;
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
      if (renewal && !payment) throw new Error('续期必须先核实新付款并填写订单号与金额。');
      if (payment && days < 1) throw new Error('付费订单有效期至少 1 天。');
    } catch (error) {
      setNotice('error', error instanceof Error ? error.message : '参数无效');
      return;
    }

    const payload: AdminMintPayload = {
      ...(renewal ? { renew_license_id: renewal.license_id, ...(renewal.tenant_id ? { tenant_id: renewal.tenant_id } : {}) } : {}),
      tier: renewal ? renewal.tier : tier,
      owner_prefix: renewal ? renewal.owner_user_id : ownerPrefix,
      ...(displayName || renewal?.display_name ? { display_name: renewal ? (renewal.display_name ?? undefined) : displayName } : {}),
      ...(billingEmail || renewal?.billing_email ? { billing_email: renewal ? (renewal.billing_email ?? undefined) : billingEmail } : {}),
      seats: renewal ? renewal.seats : seats,
      days,
      grace_days: graceDays,
      count: renewal ? 1 : count,
      ...(orderRef ? { order_ref: orderRef } : {}),
      ...(note ? { note } : {}),
      ...(payment ? { payment } : {}),
    };
    await issue(payload);
  }

  async function issue(payload: AdminMintPayload | { afdian_order: string; renew_license_id?: string }): Promise<void> {
    if (busy || !overview || ('afdian_order' in payload ? !canLookup(overview) : !canSign(overview))) return;
    const started = session;
    busy = true;
    notice = null;
    lastMinted = [];
    render();
    try {
      const result = await ports.mint(payload);
      if (started !== session) return;
      lastMinted = result.minted;
      draft = null;
      renewal = null;
      orderNumber = '';
      smartPasteFeedback = '';
      try {
        if (!acceptOverview(started, await ports.overview())) return;
        notice = {
          tone: 'ok',
          text: `成功签发 ${result.minted.length} 份授权码！右侧可直接一键复制发货话术发给买家。`,
        };
      } catch (refreshError) {
        if (handleFailure(started, refreshError)) return;
        notice = {
          tone: 'error',
          text: `已签发 ${result.minted.length} 份授权码，但台账刷新失败。请先保存右侧授权码，再手动刷新核对。`,
        };
      }
    } catch (error: unknown) {
      if (handleFailure(started, error)) return;
      notice = {
        tone: 'error',
        text: error instanceof Error ? error.message : '签发失败',
      };
    } finally {
      finishAction(started);
    }
  }

  async function handleToggleRevoke(licenseId: string, currentlyRevoked: boolean): Promise<void> {
    if (busy) return;
    const started = session;
    busy = true;
    notice = null;
    render();
    try {
      const next = currentlyRevoked ? await ports.unrevoke(licenseId) : await ports.revoke(licenseId);
      if (!acceptOverview(started, next)) return;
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
      notice = {
        tone: 'ok',
        text: action === 'delivered'
          ? '已记录交付时间。买家可在设置中粘贴激活码。'
          : '已记录全额退款并吊销授权。请同步吊销列表和会员服务台账。',
      };
    } catch (error) {
      if (handleFailure(started, error)) return;
      notice = { tone: 'error', text: error instanceof Error ? error.message : '记录失败。请刷新台账后核对。' };
    } finally {
      finishAction(started);
    }
  }

  function startRenewal(item: IssuedLicenseRecord): void {
    renewal = item;
    draft = null;
    orderNumber = '';
    confirmation = null;
    drawerOrderId = null;
    drawerCustomerId = null;
    notice = null;
    lastMinted = [];
    activeSubTab = 'issuer';
    activePreset = MINT_PRESETS.find(p => p.tier === item.tier) ?? MINT_PRESETS[0];
    render();
    container.querySelector<HTMLElement>('[name=order_ref], [name=afdian_order]')?.focus();
  }

  function prefillForCustomer(profile: CustomerProfile): void {
    renewal = null;
    drawerCustomerId = null;
    drawerOrderId = null;
    activeSubTab = 'issuer';
    const nextDraft = new FormData();
    const preset = MINT_PRESETS.find(p => p.tier === profile.highestTier) ?? MINT_PRESETS[0];
    activePreset = preset;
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
    draft = nextDraft;
    notice = { tone: 'ok', text: `已为客户「${profile.name}」预填发码表单，请选择收款快捷模板或直接填写金额。` };
    render();
  }

  function renderBlockedPanel(): void {
    const shell = el('div', 'sc-auth-shell');
    const panel = el('section', 'sc-card sc-card--brass');
    const isPrivateNeeded = blockedCode === 'license_private_issuer_required';
    const isUnauthorized = blockedCode === 'unauthorized';
    const authCanSignIn = (isPrivateNeeded || isUnauthorized) && Boolean(ports.login);
    const isOpenUnlockable = isPrivateNeeded && authState?.mode === 'open' && !authState.env_locked;
    const needsSetup = isOpenUnlockable && (!authState?.owner_password_configured || authState.owner_password_invalid);
    const canInlineLogin = authCanSignIn && !needsSetup && !(isPrivateNeeded && authState?.env_locked && authState.mode === 'open');

    panel.append(
      el('span', 'sc-eyebrow', 'TOFU STUDIO · COMMERCIAL COMMAND CENTER'),
      el('h2', 'sc-title', canInlineLogin || needsSetup ? '管理员登录 · 进入商业运营中心' : 'ToFu Studio · 暂停签发'),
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

    shell.append(panel);
    container.append(shell);
  }

  function renderKeyVaultCard(data: AdminOverview): HTMLElement {
    const keyCard = el('section', canSign(data) ? 'sc-card' : 'sc-card sc-card--brass');
    const keyHead = el('div', 'sc-card-head');
    const keyCopy = el('div');
    keyCopy.append(
      el('h3', 'sc-card-title', data.issuer ? 'Ed25519 签名密钥库 & GitHub 发布公钥' : '第 1 步 · 初始化 Ed25519 商业发码密钥库'),
      el(
        'p',
        'sc-card-desc',
        data.issuer
          ? `当前签发密钥 ID：${data.issuer.key_id} · ${canSign(data) ? '本机签发就绪 · 复制公钥值粘进 GitHub 变量即可自动打商业安装包' : '签发已暂停，请先查看顶部开售检查'}`
          : '首次使用请点右侧「一键初始化密钥」—— 零命令行，私钥仅存于本机 0600 权限文件。',
      ),
    );
    const keyActions = el('div', 'sc-btn-row');
    if (!data.issuer) {
      const initBtn = el('button', 'btn btn-primary', '一键初始化 Ed25519 签名密钥');
      initBtn.type = 'button';
      initBtn.disabled = busy || !isAuthorizedIssuerMode(data.preflight?.auth_mode) || data.preflight?.issuer !== 'missing';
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
        const restore = createButton({ label: '重新登记当前公钥', disabled: busy, onClick: () => { void handleInitKey(false); } }, doc);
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
    return keyCard;
  }

  function renderExecutiveKpis(parent: HTMLElement, data: AdminOverview): void {
    const fin = computeFinancialSummary(data);
    const kpiRow = el('div', 'sc-kpi-grid');

    // 1. CNY Net Revenue + Sparkline
    const cnyCard = el('div', 'sc-kpi sc-kpi--brass');
    const cnyTop = el('div', 'sc-kpi-top');
    cnyTop.append(
      el('span', 'sc-kpi-label', `CNY 净收款 · ${fin.cny.paidCount} 单`),
      createSparklineSvg(doc, buildSparklineValues(data, 'cny'), '#dca858'),
    );
    const cnySubText =
      (fin.cny.refundedMinor > 0n ? `已退款 ${formatMoney('CNY', fin.cny.refundedMinor)} · ` : '')
      + (fin.cny.missingCostCount > 0
        ? `${fin.cny.missingCostCount} 单未录入成本`
        : `扣除已录成本后 ${formatMoney('CNY', fin.cny.profitMinor)}`);
    cnyCard.append(
      cnyTop,
      el('strong', 'sc-kpi-value', formatMoney('CNY', fin.cny.netMinor)),
      el('small', 'sc-kpi-sub', cnySubText),
    );

    // 2. USD Net Revenue + Sparkline
    const usdCard = el('div', 'sc-kpi');
    const usdTop = el('div', 'sc-kpi-top');
    usdTop.append(
      el('span', 'sc-kpi-label', `USD 净收款 · ${fin.usd.paidCount} 单`),
      createSparklineSvg(doc, buildSparklineValues(data, 'usd'), '#6ea8fe'),
    );
    const usdSubText =
      (fin.usd.refundedMinor > 0n ? `已退款 ${formatMoney('USD', fin.usd.refundedMinor)} · ` : '')
      + (fin.usd.missingCostCount > 0
        ? `${fin.usd.missingCostCount} 单未录入成本`
        : `扣除已录成本后 ${formatMoney('USD', fin.usd.profitMinor)}`);
    usdCard.append(
      usdTop,
      el('strong', 'sc-kpi-value', formatMoney('USD', fin.usd.netMinor)),
      el('small', 'sc-kpi-sub', usdSubText),
    );

    // 3. Active Licenses & Seats + Proportional Mix Bar
    const activeCard = el('div', 'sc-kpi');
    const activeTotal = data.stats.active_pro + data.stats.active_lab + data.stats.active_enterprise;
    const activeTop = el('div', 'sc-kpi-top');
    activeTop.append(
      el('span', 'sc-kpi-label', `有效授权 · 在用 ${fin.totalActiveSeats} 席`),
      el('span', 'sc-badge ' + (fin.expiringSoonCount > 0 ? 'sc-badge--warn' : 'sc-badge--ok'),
        fin.expiringSoonCount > 0 ? `${fin.expiringSoonCount} 份30天内到期` : '续期健康'),
    );
    const mixBar = el('div', 'sc-mini-progress');
    const mixDenom = Math.max(activeTotal, 1);
    for (const [cnt, color] of [
      [data.stats.active_pro, '#dca858'],
      [data.stats.active_lab, '#45c493'],
      [data.stats.active_enterprise, '#6ea8fe'],
    ] as const) {
      if (cnt <= 0) continue;
      const seg = el('span');
      seg.style.width = `${(cnt / mixDenom) * 100}%`;
      seg.style.background = color;
      mixBar.append(seg);
    }
    activeCard.append(
      activeTop,
      el('strong', 'sc-kpi-value', String(activeTotal)),
      mixBar,
      el('small', 'sc-kpi-sub', `Pro ${data.stats.active_pro} · Lab ${data.stats.active_lab} · 企业 ${data.stats.active_enterprise}`),
    );

    // 4. Issuance & Delivery Health
    const opsCard = el('div', 'sc-kpi');
    const opsTop = el('div', 'sc-kpi-top');
    opsTop.append(
      el('span', 'sc-kpi-label', '累计签发 / 已吊销'),
      el('span', 'sc-badge ' + (fin.pendingDeliveryCount > 0 ? 'sc-badge--revoked' : 'sc-badge--ok'),
        fin.pendingDeliveryCount > 0 ? `${fin.pendingDeliveryCount} 单待发货` : `交付率 ${fin.deliveryRatePct}%`),
    );
    opsCard.append(
      opsTop,
      el('strong', 'sc-kpi-value', `${data.stats.total_issued} / ${data.stats.revoked_count}`),
      el('small', 'sc-kpi-sub', `活跃试用 ${fin.activeTrialCount} 份 · 已到期 ${fin.lapsedCount} 份（含试用与未售）`),
    );

    kpiRow.append(cnyCard, usdCard, activeCard, opsCard);
    parent.append(
      kpiRow,
      el('p', 'sc-card-desc', '收款仅统计签发时经核实的订单，分币种精确核算，不虚构未售库存。净收款已减全额退款，不含税费。'),
    );
  }

  function renderSmartRadar(parent: HTMLElement, data: AdminOverview): void {
    const insights = buildSmartInsights(data);
    const radar = el('section', 'sc-radar');
    radar.dataset.smartRadar = 'true';
    const head = el('div', 'sc-card-head');
    const left = el('div');
    left.append(
      el('h3', 'sc-card-title', '智能经营雷达 · 管理者行动清单'),
      el('p', 'sc-card-desc', '系统实时扫描台账中的待发货、30天内续费窗口、试用转化与流失风险，按优先级排序。'),
    );
    head.append(left);
    if (insights.length > 0) {
      head.append(el('span', 'sc-badge sc-badge--brass', `${insights.length} 项待关注`));
    } else {
      head.append(el('span', 'sc-badge sc-badge--ok', '全部健康'));
    }
    radar.append(head);

    if (insights.length === 0) {
      if (data.issued.length === 0) {
        const emptyGrid = el('div', 'sc-radar-grid');
        for (const [badge, title, desc, targetTab] of [
          ['里程碑 1', '初始化密钥并同步公钥到 GitHub', '一次配置完成，之后所有 GitHub 自动打出的桌面安装包都会启用商业验签。', 'deploy'],
          ['里程碑 2', '用下方快捷按钮发出第 1 份授权码', '收到微信/支付宝或海外 MoR 首单后，3 秒出码并一键复制中/英文发货话术。', 'issuer'],
          ['里程碑 3', '持续追踪客户续费与渠道转化', '有数据后这里会自动亮起待发货提醒、30天续费预警与 14 天试用转化跟进。', 'customers'],
        ] as const) {
          const card = el('div', 'sc-insight-card sc-insight-card--info');
          card.append(
            el('span', 'sc-badge sc-badge--info', badge),
            el('h4', 'sc-insight-title', title),
            el('p', 'sc-insight-desc', desc),
          );
          if (targetTab !== 'issuer') {
            const btn = el('button', 'btn btn-secondary btn-sm', targetTab === 'deploy' ? '去发布与安全中心' : '查看客户档案');
            btn.type = 'button';
            btn.style.width = 'fit-content';
            btn.addEventListener('click', () => {
              activeSubTab = targetTab;
              render();
            });
            card.append(btn);
          }
          emptyGrid.append(card);
        }
        radar.append(emptyGrid);
      } else {
        const calm = el('div', 'sc-notice sc-notice--ok', '今日运营状态极佳：无待发订单、无 30 天内到期风险、无未处理异常。');
        radar.append(calm);
      }
      parent.append(radar);
      return;
    }

    const grid = el('div', 'sc-radar-grid');
    const ledger = subscriptionLedger(data);
    for (const item of insights) {
      const card = el('div', `sc-insight-card sc-insight-card--${item.severity}`);
      const badgeTone = item.severity === 'urgent'
        ? 'revoked'
        : item.severity === 'opportunity'
          ? 'brass'
          : item.severity === 'warning'
            ? 'warn'
            : 'info';
      card.append(
        el('span', `sc-badge sc-badge--${badgeTone}`, item.badge),
        el('h4', 'sc-insight-title', item.title),
        el('p', 'sc-insight-desc', item.detail),
      );
      const actions = el('div', 'sc-btn-row');
      const primary = el('button', item.severity === 'urgent' ? 'btn btn-primary btn-sm' : 'btn btn-secondary btn-sm', item.actionLabel);
      primary.type = 'button';
      primary.dataset.radarAction = item.id;
      primary.addEventListener('click', () => {
        if (item.actionKind === 'filter_pending') {
          filter = 'pending';
          activeSubTab = 'orders';
          render();
        } else if (item.actionKind === 'filter_lapsed') {
          filter = 'lapsed';
          activeSubTab = 'orders';
          render();
        } else if (item.actionKind === 'open_deploy') {
          activeSubTab = 'deploy';
          render();
        } else if (item.actionKind === 'copy_renewal' && item.targetRecord) {
          const row = ledger.rows.find(r => r.record.license_id === item.targetRecord!.license_id);
          void copyText(buildRenewalReminderMessage(item.targetRecord, row?.state.remaining, 'zh')).then(copied);
        } else if (item.actionKind === 'copy_trial' && item.targetRecord) {
          const row = ledger.rows.find(r => r.record.license_id === item.targetRecord!.license_id);
          void copyText(buildTrialConversionMessage(item.targetRecord, row?.state.remaining)).then(copied);
        }
      });
      actions.append(primary);

      if (item.secondaryActionLabel) {
        const sec = el('button', 'btn btn-secondary btn-sm', item.secondaryActionLabel);
        sec.type = 'button';
        sec.addEventListener('click', () => {
          filter = item.actionKind === 'copy_renewal' ? 'expiringSoon' : 'trial';
          activeSubTab = 'orders';
          render();
        });
        actions.append(sec);
      } else if (item.targetRecord && item.actionKind === 'filter_pending') {
        const inspect = el('button', 'btn btn-secondary btn-sm', '直接处理首单');
        inspect.type = 'button';
        inspect.addEventListener('click', () => {
          drawerOrderId = item.targetRecord!.license_id;
          drawerCustomerId = null;
          drawerOutreach = 'delivery_zh';
          render();
        });
        actions.append(inspect);
      }
      card.append(actions);
      grid.append(card);
    }
    radar.append(grid);
    parent.append(radar);
  }

  function renderChartsPanel(parent: HTMLElement, data: AdminOverview): void {
    const fin = computeFinancialSummary(data);
    const grid = el('div', 'sc-charts-grid');

    // Left: Revenue & Issuance Trend Chart
    const trendCard = el('section', 'sc-card');
    const trendHead = el('div', 'sc-card-head');
    const trendLeft = el('div');
    trendLeft.append(
      el('h3', 'sc-card-title', '收款与增长趋势'),
      el('p', 'sc-card-desc', '悬停柱体查看区间明细，直观把握推广节奏与放量节点。'),
    );
    const controls = el('div', 'sc-btn-row');
    for (const [m, label] of [['cny', 'CNY'], ['usd', 'USD'], ['count', '发码量']] as const) {
      const b = el('button', 'btn btn-sm ' + (trendMetric === m ? 'btn-primary' : 'btn-secondary'), label);
      b.type = 'button';
      b.dataset.trendMetric = m;
      b.addEventListener('click', () => {
        trendMetric = m;
        render();
      });
      controls.append(b);
    }
    for (const [r, label] of [['30d', '30天'], ['90d', '90天'], ['all', '全部']] as const) {
      const b = el('button', 'btn btn-sm ' + (trendRange === r ? 'btn-primary' : 'btn-secondary'), label);
      b.type = 'button';
      b.dataset.trendRange = r;
      b.addEventListener('click', () => {
        trendRange = r;
        render();
      });
      controls.append(b);
    }
    trendHead.append(trendLeft, controls);
    const series = buildTrendSeries(data, trendRange, trendMetric);
    const accent = trendMetric === 'cny' ? '#dca858' : trendMetric === 'usd' ? '#6ea8fe' : '#45c493';
    const chart = createTrendChart(
      doc,
      series,
      bucket => trendMetric === 'cny'
        ? formatMoney('CNY', bucket.minor)
        : trendMetric === 'usd'
          ? formatMoney('USD', bucket.minor)
          : `${bucket.count} 份`,
      accent,
    );
    trendCard.append(trendHead, chart);

    // Right: Tier Donut + Channel Mix Bars
    const mixCard = el('section', 'sc-card');
    mixCard.append(
      el('h3', 'sc-card-title', '版本结构与收款渠道占比'),
      el('p', 'sc-card-desc', '一眼识别主力收入档位与最有效获客渠道。'),
    );
    const slices = fin.tierBreakdown.map(t => ({
      label: t.label,
      value: t.activeCount,
      color: t.color,
      sublabel: `${t.activeCount} 份 · ${t.activeSeats} 席`,
    }));
    const donut = createDonutChart(doc, slices, String(fin.totalActiveSeats), '在用总席位');
    mixCard.append(donut);

    const channelBars = el('div', 'sc-channel-bars');
    if (fin.channelBreakdown.length === 0) {
      channelBars.append(el('p', 'sc-card-desc', '签发订单后，系统将自动归类微信/支付宝、海外 MoR 与课题组对公渠道占比。'));
    } else {
      const maxCh = Math.max(...fin.channelBreakdown.map(c => c.count), 1);
      for (const ch of fin.channelBreakdown.slice(0, 5)) {
        const row = el('div', 'sc-channel-row');
        const moneyParts = [
          ch.cnyNetMinor > 0n ? formatMoney('CNY', ch.cnyNetMinor) : '',
          ch.usdNetMinor > 0n ? formatMoney('USD', ch.usdNetMinor) : '',
        ].filter(Boolean).join(' + ');
        const headRow = el('div', 'sc-channel-head');
        headRow.append(
          el('span', '', ch.label),
          el('span', '', `${ch.count} 笔${moneyParts ? ` · ${moneyParts}` : ''}`),
        );
        const track = el('div', 'sc-channel-track');
        const fill = el('div', 'sc-channel-fill');
        fill.style.width = `${Math.max(8, (ch.count / maxCh) * 100)}%`;
        fill.style.background = ch.color;
        track.append(fill);
        row.append(headRow, track);
        channelBars.append(row);
      }
    }
    mixCard.append(channelBars);

    grid.append(trendCard, mixCard);
    parent.append(grid);
  }

  function renderMintStudio(parent: HTMLElement, data: AdminOverview): void {
    if (renewal) {
      const banner = el('section', 'sc-card sc-card--brass');
      const head = el('div', 'sc-card-head');
      const copy = el('div');
      copy.append(
        el('h3', 'sc-card-title', '续期模式 · ' + (renewal.display_name || renewal.owner_user_id)),
        el('p', 'sc-card-desc', `原证书 ${renewal.license_id} · 原到期 ${fmtDate(renewal.expires_at)}。请先核实新订单是同一买家。续期从原到期时间和现在中较晚者起算，需交付新码。`),
      );
      const cancel = el('button', 'btn btn-secondary btn-sm', '取消续期');
      cancel.type = 'button';
      cancel.disabled = busy;
      cancel.onclick = () => { renewal = null; draft = null; orderNumber = ''; render(); };
      head.append(copy, cancel);
      banner.append(head);
      parent.append(banner);
    }

    const mintCard = el('section', 'sc-card');
    mintCard.id = 'studioMintWorkbench';
    const mintHead = el('div', 'sc-card-head');
    const mintCopy = el('div');
    mintCopy.append(
      el('h3', 'sc-card-title', renewal ? '人工核款并顺延续期' : '智能签发工作台 · 3 秒极速发码'),
      el('p', 'sc-card-desc', '支持粘贴微信/支付宝/海外邮件收款原文自动解析，或点快捷按钮一键填单；右侧实时预览授权卡并防重单。'),
    );
    mintHead.append(mintCopy);
    mintCard.append(mintHead);

    const split = el('div', 'sc-mint-split');
    const leftCol = el('div', 'sc-mint-form');
    const rightCol = el('div', 'sc-pass-stack');

    // Smart Paste Auto-Fill Bar
    if (!renewal) {
      const pasteBox = el('div', 'sc-smart-paste');
      const pasteLabel = el('div', 'sc-btn-row');
      pasteLabel.append(
        el('span', 'sc-badge sc-badge--brass', '✨ 智能填单'),
        el('span', 'sc-card-desc', '粘贴微信/支付宝转账消息、海外 MoR 邮件或客户信息，自动提取邮箱、金额、订单号与方案'),
      );
      const pasteRow = el('div', 'sc-smart-paste-row');
      const pasteInput = el('input', 'settings-input');
      pasteInput.type = 'text';
      pasteInput.placeholder = '例如：微信收款 ¥199.00，付款人：张同学 zhang@tsinghua.edu.cn 订单号 WX-2026122501';
      pasteInput.dataset.smartPasteInput = 'true';
      const applyBtn = el('button', 'btn btn-secondary btn-sm', '智能识别并填充');
      applyBtn.type = 'button';
      applyBtn.dataset.smartPasteApply = 'true';
      pasteRow.append(pasteInput, applyBtn);
      pasteBox.append(pasteLabel, pasteRow);
      if (smartPasteFeedback) {
        pasteBox.append(el('p', 'sc-card-desc', smartPasteFeedback));
      }
      leftCol.append(pasteBox);

      const applySmartPaste = () => {
        const parsed = parseSmartOrderText(pasteInput.value);
        smartPasteFeedback = parsed.summary;
        if (parsed.matchedFields.length === 0) {
          render();
          return;
        }
        const targetPreset = parsed.values.presetId
          ? (MINT_PRESETS.find(p => p.id === parsed.values.presetId) ?? activePreset)
          : activePreset;
        activePreset = targetPreset;
        const nextDraft = new FormData();
        nextDraft.set('tier', targetPreset.tier);
        nextDraft.set('seats', String(targetPreset.seats));
        nextDraft.set('days', String(targetPreset.days));
        nextDraft.set('grace_days', '0');
        nextDraft.set('count', '1');
        nextDraft.set('owner_prefix', targetPreset.ownerPrefix);
        nextDraft.set('display_name', parsed.values.display_name ?? '');
        nextDraft.set('billing_email', parsed.values.billing_email ?? '');
        nextDraft.set('currency', parsed.values.currency ?? '');
        nextDraft.set('amount', parsed.values.amount ?? '');
        nextDraft.set('cost', '');
        nextDraft.set(
          'order_ref',
          parsed.values.order_ref
            || (parsed.values.currency === 'USD' ? makeOrderRef('MOR') : parsed.values.currency === 'CNY' ? makeOrderRef('WX') : ''),
        );
        nextDraft.set('note', parsed.values.note ?? targetPreset.note);
        draft = nextDraft;
        render();
      };
      applyBtn.addEventListener('click', applySmartPaste);
      pasteInput.addEventListener('keydown', e => {
        if (e.key === 'Enter') {
          e.preventDefault();
          applySmartPaste();
        }
      });
    }

    const form = el('form', 'sc-mint-form');
    form.addEventListener('submit', e => {
      e.preventDefault();
      void handleMintSubmit(form);
    });

    if (!renewal) {
      const quickBar = el('div', 'sc-quick-fill');
      quickBar.append(el('span', 'sc-quick-label', '1 键常用订单：'));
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
          smartPasteFeedback = '';
          render();
        });
        quickBar.append(qBtn);
      }
      leftCol.append(quickBar);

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
      leftCol.append(presetRow);
    }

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

    const currency = createField({
      label: '已核实收款',
      choices: [
        { value: '', label: '未记收款（试用/库存）' },
        { value: 'CNY', label: 'CNY · 人民币' },
        { value: 'USD', label: 'USD · 美元' },
      ],
    }, doc);
    currency.control.setAttribute('name', 'currency');
    currency.control.classList.add('settings-input');

    // Primary clean fields (6 essentials + note)
    const primaryGrid = el('div', 'sc-form-grid');
    primaryGrid.append(
      addField('display_name', '客户称呼 / 课题组名', '', 'text', '如：张同学 / 清华 NLP 组'),
      addField('billing_email', '客户邮箱（选填）', '', 'email', 'buyer@university.edu'),
      addField('order_ref', '订单号（防重复 & 对账）', '', 'text', '点上方快捷按钮自动生成，或贴平台单号'),
      tierWrap,
      currency.el,
      addField('amount', '实收金额', '', 'text', '如 199.00'),
    );
    const noteInput = addField('note', '内部备注', activePreset.note, 'text', '如：微信直连第 1 单');
    noteInput.classList.add('sc-field--wide');
    primaryGrid.append(noteInput);

    // Advanced parameters folded cleanly (stay inside <form> so submit & tests work identically)
    const advFold = el('details', 'sc-fold');
    advFold.append(createDisclosureSummary(doc, '高级参数（席位数 · 有效天数 · 宽限期 · 批量发码 · 渠道成本）'));
    const advGrid = el('div', 'sc-form-grid');
    advGrid.append(
      addField('seats', '席位数', String(activePreset.seats), 'number'),
      addField('days', '有效天数（付费至少 1 天）', String(activePreset.days), 'number'),
      addField('grace_days', '到期后离线宽限天数', '0', 'number'),
      addField('count', '批量数量（1~100）', '1', 'number'),
      addField('owner_prefix', '标识前缀', activePreset.ownerPrefix, 'text'),
      addField('cost', '直接成本 / 手续费（选填）', '', 'text', '如 3.50'),
    );
    advFold.append(advGrid);

    const submitRow = el('div', 'sc-btn-row');
    const submitBtn = el('button', 'btn btn-primary', data.issuer ? (renewal ? '人工核款并续期' : '立即签发离线授权码') : '请先初始化签名密钥');
    submitBtn.type = 'submit';
    submitBtn.disabled = busy || !canSign(data);
    submitBtn.dataset.studioMintSubmit = 'true';
    submitRow.append(submitBtn);

    form.append(primaryGrid, advFold, submitRow);

    if (draft) {
      for (const [name, value] of draft) {
        const field = form.elements.namedItem(name);
        if (field instanceof HTMLInputElement || field instanceof HTMLSelectElement) field.value = String(value);
      }
    }
    if (renewal) {
      for (const [key, value] of Object.entries({
        tier: renewal.tier,
        seats: renewal.seats,
        count: 1,
        owner_prefix: renewal.owner_user_id,
        display_name: renewal.display_name ?? '',
        billing_email: renewal.billing_email ?? '',
      })) {
        const control = form.elements.namedItem(key) as HTMLInputElement | HTMLSelectElement;
        control.value = String(value);
        control.disabled = true;
      }
      (form.elements.namedItem('days') as HTMLInputElement).min = '1';
    }
    leftCol.append(form);

    // Right Column: Live Metallic License Pass Preview + Fresh Delivery Drawer
    const passCard = el('div', 'sc-pass-card');
    const passTop = el('div', 'sc-pass-top');
    const passBrand = el('span', 'sc-pass-brand', 'TOFU STUDIO · ED25519 LICENSE');
    const passTierBadge = el('span', 'sc-badge sc-badge--brass', 'STUDIO PRO');
    passTop.append(passBrand, passTierBadge);
    const passCustomer = el('div', 'sc-pass-customer', '待填写客户称呼');
    const passEmail = el('div', 'sc-card-desc', '客户邮箱（选填） · 离线激活无需联网');
    const passMeta = el('div', 'sc-pass-meta');

    const mkKv = (label: string) => {
      const box = el('div', 'sc-pass-kv');
      const strong = el('strong', '', '—');
      box.append(el('span', '', label), strong);
      return { box, strong };
    };
    const kvSeats = mkKv('席位与数量');
    const kvExpiry = mkKv('预计到期日');
    const kvAmount = mkKv('核实收款');
    const kvOrder = mkKv('关联订单号');
    passMeta.append(kvSeats.box, kvExpiry.box, kvAmount.box, kvOrder.box);
    const dupWarn = el('div', 'sc-notice sc-notice--error');
    dupWarn.style.display = 'none';
    passCard.append(passTop, passCustomer, passEmail, passMeta, dupWarn);

    const updatePassPreview = () => {
      const fd = new FormData(form);
      const tVal = String(fd.get('tier') || activePreset.tier);
      const tierLabel = tVal === 'lab' ? 'RESEARCH LAB' : tVal === 'enterprise' ? 'ENTERPRISE' : 'STUDIO PRO';
      passTierBadge.textContent = tierLabel;
      const dName = String(fd.get('display_name') || '').trim();
      const bEmail = String(fd.get('billing_email') || '').trim();
      const seatsN = Number(fd.get('seats') || activePreset.seats || 1);
      const countN = Number(fd.get('count') || 1);
      const daysN = Number(fd.get('days') || activePreset.days || 0);
      const cur = String(fd.get('currency') || '');
      const amt = String(fd.get('amount') || '').trim();
      const cst = String(fd.get('cost') || '').trim();
      const ref = String(fd.get('order_ref') || '').trim();

      passCustomer.textContent = dName || (renewal ? (renewal.display_name || renewal.owner_user_id) : '待填写客户称呼');
      passEmail.textContent = bEmail ? `${bEmail} · 本地离线验签` : '未填邮箱 · 本地离线验签，断网可用';
      kvSeats.strong.textContent = countN > 1 ? `${seatsN} 席 × ${countN} 份` : `${seatsN} 席位`;

      const nowSec = data.as_of ?? Math.floor(Date.now() / 1000);
      const baseSec = renewal?.expires_at && renewal.expires_at > nowSec ? renewal.expires_at : nowSec;
      kvExpiry.strong.textContent = daysN > 0 ? `${fmtDateDay(baseSec + daysN * 86400)}（${daysN}天）` : '永久有效';

      if (cur && amt) {
        const sym = cur === 'CNY' ? '¥' : '$';
        kvAmount.strong.textContent = cst ? `${sym}${amt}（成本 ${sym}${cst}）` : `${sym}${amt}`;
      } else {
        kvAmount.strong.textContent = '免费试用 / 未记收款';
      }
      kvOrder.strong.textContent = ref || '未关联订单';

      const duplicate = ref && data.issued.find(r => (r.order_ref ?? '').toLowerCase() === ref.toLowerCase());
      if (duplicate) {
        dupWarn.style.display = 'flex';
        dupWarn.textContent = `⚠️ 订单号 ${ref} 已存在于台账（${duplicate.license_id}），请核对避免重复发码。`;
      } else {
        dupWarn.style.display = 'none';
      }
    };

    form.addEventListener('input', updatePassPreview);
    form.addEventListener('change', updatePassPreview);
    updatePassPreview();
    rightCol.append(passCard);

    // Freshly minted delivery drawer right inside right column
    if (lastMinted.length > 0) {
      const resultBox = el('div', 'sc-mint-result');
      const head = el('div', 'sc-card-head');
      head.append(el('strong', '', `🎉 刚签发 ${lastMinted.length} 份授权码（即刻发货）`));
      const first = lastMinted[0];
      const actions = el('div', 'sc-btn-row');
      const copyZh = el('button', 'btn btn-emerald btn-sm', '复制中文微信发货话术');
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
      const csvBtn = el('button', 'btn btn-secondary btn-sm', '导出 CSV');
      csvBtn.type = 'button';
      csvBtn.addEventListener('click', () => downloadCsv(buildCsvExport(lastMinted), `tofu-licenses-${Date.now()}.csv`));
      actions.append(copyZh, copyEn, copyTok, csvBtn);

      if (first.payment && first.order_ref && !first.delivered_at) {
        const markDone = el('button', 'btn btn-primary btn-sm', '标记已交付');
        markDone.type = 'button';
        markDone.addEventListener('click', () => {
          confirmation = { record: first, action: 'delivered' };
          activeSubTab = 'orders';
          render();
        });
        actions.append(markDone);
      }

      const preview = el('textarea', 'sc-token-preview');
      preview.readOnly = true;
      preview.rows = Math.min(5, Math.max(2, lastMinted.length));
      preview.value = lastMinted.map(m => m.token).join('\n');
      resultBox.append(head, preview, actions);
      rightCol.append(resultBox);
    }

    split.append(leftCol, rightCol);
    mintCard.append(split);
    parent.append(mintCard);
  }

  function renderIssuerView(parent: HTMLElement): void {
    const data = overview;
    if (!data) return;

    // 1. Executive KPI Strip
    renderExecutiveKpis(parent, data);

    // 2. If key is missing or untrusted, hoist Key Setup card to top for zero friction!
    if (!canSign(data)) {
      parent.append(renderKeyVaultCard(data));
    }

    // 3. Smart Operational Radar
    renderSmartRadar(parent, data);

    // 4. Visual Intelligence Charts
    renderChartsPanel(parent, data);

    // 5. Smart 2-Column Mint Studio
    renderMintStudio(parent, data);

    // 6. Key Vault (when already ready, placed cleanly after Mint Studio)
    if (canSign(data)) {
      parent.append(renderKeyVaultCard(data));
    }

    // 7. Optional legacy Afdian lookup folded neatly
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
        void issue({ afdian_order: orderNumber, ...(renewal && { renew_license_id: renewal.license_id }) });
      });
      if (data.afdian_configured === false) {
        check.disabled = true;
        verify.append(el('p', 'sc-card-desc', '当前未启用爱发电查单，不影响上方微信/支付宝/海外 MoR 正常发码。'));
      }
      afdianFold.append(verify);
      parent.append(afdianFold);
    }

    // 8. Recent Issued Ledger (keeps revoke/deliver/renew reachable from default tab too)
    renderLedger(parent, data);
  }

  function renderLedger(parent: HTMLElement, data: AdminOverview): void {
    const ledger = subscriptionLedger(data);
    const ledgerCard = el('section', 'sc-card');
    const ledgerHead = el('div', 'sc-card-head');
    ledgerHead.append(el('h3', 'sc-card-title', `已签发订单台账 (${data.issued.length})`));

    const ledgerTools = el('div', 'sc-btn-row');
    const search = el('input', 'settings-input');
    search.type = 'search';
    search.placeholder = '搜订单号、客户、邮箱、证书…';
    search.value = searchQuery;

    const sortSel = el('select', 'settings-input');
    sortSel.setAttribute('aria-label', '排序方式');
    for (const [val, label] of [['newest', '最新签发'], ['expiring', '最快到期'], ['amount', '金额优先']] as const) {
      const opt = doc.createElement('option');
      opt.value = val;
      opt.textContent = label;
      opt.selected = sortMode === val;
      sortSel.append(opt);
    }
    sortSel.addEventListener('change', () => {
      sortMode = sortSel.value as SortMode;
      renderMatches();
    });

    const exportAllBtn = el('button', 'btn btn-secondary btn-sm', '导出全部授权码');
    exportAllBtn.type = 'button';
    exportAllBtn.disabled = data.issued.length === 0;
    exportAllBtn.addEventListener('click', () => downloadCsv(buildCsvExport(data.issued), 'tofu-all-issued-licenses.csv'));
    const sales = createButton({
      label: '导出核款 CSV',
      size: 'sm',
      disabled: !data.issued.some(record => record.payment),
      onClick: () => downloadCsv(buildSalesCsv(data.issued), 'tofu-receipts.csv'),
    }, doc);
    sales.classList.add('btn', 'btn-secondary', 'btn-sm');
    ledgerTools.append(search, sortSel, sales, exportAllBtn);
    ledgerHead.append(ledgerTools);
    ledgerCard.append(ledgerHead);

    const choices = el('div', 'sc-btn-row');
    for (const [key, label] of Object.entries(filters) as [OrderFilter, string][]) {
      const button = el('button', 'btn btn-sm ' + (filter === key ? 'btn-primary' : 'btn-secondary'),
        label + ' ' + ledger.counts[key]);
      button.type = 'button';
      button.dataset.orderFilter = key;
      button.setAttribute('aria-pressed', String(filter === key));
      button.onclick = () => { filter = key; confirmation = null; render(); };
      choices.append(button);
    }
    const reload = el('button', 'btn btn-secondary btn-sm', '刷新台账');
    reload.type = 'button';
    reload.disabled = busy;
    reload.onclick = () => { void recheck(); };
    choices.append(reload);
    ledgerCard.append(
      choices,
      el('p', 'sc-card-desc', '按签发机时间 ' + fmtDate(ledger.now) + ' 计算。点击任意行右侧「详情」可打开完整时间轴与多语种话术抽屉。'),
    );

    if (confirmation) {
      const { record, action } = confirmation;
      const panel = el('section', 'sc-card sc-card--brass');
      const confirm = el('button', 'btn btn-primary btn-sm', action === 'delivered' ? '确认已交付' : '确认已全额退款并吊销');
      confirm.type = 'button';
      confirm.dataset.confirmOrder = record.license_id;
      confirm.disabled = busy;
      confirm.onclick = () => { void fulfill(record, action); };
      const cancel = el('button', 'btn btn-secondary btn-sm', '取消');
      cancel.type = 'button';
      cancel.onclick = () => { confirmation = null; render(); };
      const actions = el('div', 'sc-btn-row');
      actions.append(confirm, cancel);
      panel.append(
        el('strong', '', `订单 ${record.order_ref} · ${record.license_id}`),
        el('p', 'sc-card-desc', action === 'delivered'
          ? '请确认已通过原订单渠道把这份授权交给正确买家。此操作不会发送消息。'
          : '仅在支付平台已完成全额退款后确认。此操作不会划款，将永久吊销该授权。离线设备需同步吊销列表。'),
        actions,
      );
      ledgerCard.append(panel);
    }

    const matches = el('div', '');
    ledgerCard.append(matches);

    const sortRows = (rows: LedgerRow[]): LedgerRow[] => {
      const copy = [...rows];
      if (sortMode === 'expiring') {
        copy.sort((a, b) => (a.state.remaining ?? 999999) - (b.state.remaining ?? 999999));
      } else if (sortMode === 'amount') {
        const val = (r: IssuedLicenseRecord) => r.payment ? r.payment.amount_minor * (r.payment.currency === 'USD' ? 7 : 1) : 0;
        copy.sort((a, b) => val(b.record) - val(a.record));
      } else {
        copy.sort((a, b) => b.record.issued_at - a.record.issued_at);
      }
      return copy;
    };

    const renderMatches = () => {
      matches.replaceChildren();
      const filtered = sortRows(ledger.rows.filter(({ record: item, state }) => {
        if (!state.matches[filter]) return false;
        if (!searchQuery) return true;
        return [item.license_id, item.display_name, item.billing_email, item.order_ref, item.note, item.tier, item.owner_user_id]
          .filter(Boolean)
          .some(v => String(v).toLowerCase().includes(searchQuery));
      }));

      if (!filtered.length) {
        const empty = !data.issued.length
          ? '还没有签发记录。请先在收款端核实订单和买家，再到上方工作台签发首份授权。'
          : filter === 'pending' && !searchQuery
            ? '当前没有待交付的授权。'
            : '没有匹配记录，请调整筛选或搜索条件。';
        matches.append(el('p', 'sc-card-desc', empty));
        return;
      }

      const tableWrap = el('div', 'sc-table-wrap');
      const table = el('table', 'settings-table');
      const thead = doc.createElement('thead');
      thead.innerHTML = '<tr><th>订单与收款</th><th>客户与授权</th><th>有效期至</th><th>状态</th><th>操作</th></tr>';
      const tbody = doc.createElement('tbody');

      for (const { record: item, state } of filtered) {
        const tr = doc.createElement('tr');
        const channel = inferChannel(item);

        const td1 = doc.createElement('td');
        td1.append(el('strong', '', item.order_ref || '未关联订单'));
        if (item.payment) {
          const chLabel = item.payment_source === 'afdian' ? '爱发电' : channel.label;
          td1.append(el('p', 'sc-card-desc', chLabel + ' · ' + formatMoney(item.payment.currency, BigInt(item.payment.amount_minor))));
        } else {
          td1.append(el('p', 'sc-card-desc', channel.label));
        }

        const td2 = doc.createElement('td');
        td2.append(el('strong', '', item.display_name || item.owner_user_id));
        if (item.billing_email) td2.append(el('p', 'sc-card-desc', item.billing_email));
        const details = el('details', 'sc-card-desc');
        details.append(
          createDisclosureSummary(details.ownerDocument, item.tier.toUpperCase() + ' · ' + item.seats + ' 席'),
          el('code', '', item.license_id),
          el('p', 'sc-card-desc', '签发 ' + fmtDate(item.issued_at)),
        );
        if (item.renewed_from) details.append(el('p', 'sc-card-desc', '续自 ' + item.renewed_from));
        td2.append(details);

        const td3 = doc.createElement('td');
        td3.append(el('span', '', fmtDateDay(item.expires_at)));
        if (state.remaining != null) {
          const remBadge = el(
            'span',
            'sc-badge ' + (state.remaining <= 30 ? 'sc-badge--warn' : 'sc-badge--muted'),
            '剩余 ' + state.remaining + ' 天',
          );
          remBadge.style.marginTop = '4px';
          remBadge.style.display = 'inline-flex';
          td3.append(doc.createElement('br'), remBadge);
        }
        if (state.status === '宽限期') td3.append(el('p', 'sc-card-desc', '宽限至 ' + fmtDate(item.grace_until)));

        const td4 = doc.createElement('td');
        const badgeTone = !state.active
          ? 'revoked'
          : state.pending
            ? 'warn'
            : state.expiringSoon
              ? 'brass'
              : 'ok';
        td4.append(el('span', `sc-badge sc-badge--${badgeTone}`, state.label));
        for (const history of [
          item.delivered_at && '交付 ' + fmtDateDay(item.delivered_at),
          item.refunded_at && '退款 ' + fmtDateDay(item.refunded_at),
        ]) {
          if (history) td4.append(el('p', 'sc-card-desc', history));
        }

        const td5 = doc.createElement('td');
        const rowBtns = el('div', 'sc-btn-row');
        const detailBtn = el('button', 'btn btn-secondary btn-sm', '详情');
        detailBtn.type = 'button';
        detailBtn.dataset.orderInspect = item.license_id;
        detailBtn.addEventListener('click', () => {
          drawerOrderId = item.license_id;
          drawerCustomerId = null;
          drawerOutreach = state.expiringSoon ? 'renewal_zh' : state.trial ? 'trial_zh' : 'delivery_zh';
          render();
        });
        rowBtns.append(detailBtn);

        const cpBtn = el('button', 'btn btn-secondary btn-sm', '复制码');
        cpBtn.type = 'button';
        cpBtn.addEventListener('click', () => { void copyText(item.token).then(copied); });
        const msgBtn = el('button', 'btn btn-secondary btn-sm', '发货话术');
        msgBtn.type = 'button';
        msgBtn.addEventListener('click', () => { void copyText(buildCustomerDeliveryMessage(item, 'zh')).then(copied); });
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
          const button = el('button', 'btn btn-secondary btn-sm', label);
          button.dataset.orderAction = action;
          button.type = 'button';
          button.disabled = busy;
          button.onclick = () => {
            notice = null;
            confirmation = { record: item, action };
            render();
            parent.ownerDocument.querySelector<HTMLElement>('[data-confirm-order]')?.focus();
          };
          rowBtns.append(button);
        };
        if (state.pending) confirmAction('delivered', '记录交付');
        if (state.canRenew) {
          const renew = el('button', 'btn btn-secondary btn-sm', '续期');
          renew.type = 'button';
          renew.dataset.orderRenew = item.license_id;
          renew.disabled = busy;
          renew.onclick = () => startRenewal(item);
          rowBtns.append(renew);
        }
        if (!item.refunded_at) rowBtns.append(revBtn);
        else rowBtns.append(el('span', 'sc-card-desc', '已永久吊销'));
        if (state.canRefund) confirmAction('refunded', '记录全额退款');

        td5.append(rowBtns);
        tr.append(td1, td2, td3, td4, td5);
        tbody.append(tr);
      }

      table.append(thead, tbody);
      tableWrap.append(table);
      matches.append(tableWrap);
    };

    search.addEventListener('input', () => {
      searchQuery = search.value.trim().toLowerCase();
      renderMatches();
    });
    renderMatches();
    parent.append(ledgerCard);
  }

  function renderCustomersView(parent: HTMLElement, data: AdminOverview): void {
    const profiles = buildCustomerProfiles(data);
    const card = el('section', 'sc-card');
    const head = el('div', 'sc-card-head');
    const titleWrap = el('div');
    titleWrap.append(
      el('h3', 'sc-card-title', `客户 360° 档案 (${profiles.length} 位)`),
      el('p', 'sc-card-desc', '自动按邮箱、客户标识与续费链条合并同一客户的历史证书，精准呈现累计贡献 (LTV)、席位与续费机会。'),
    );
    const searchInput = el('input', 'settings-input');
    searchInput.type = 'search';
    searchInput.placeholder = '搜客户名、邮箱、标识…';
    searchInput.value = customerSearch;
    head.append(titleWrap, searchInput);
    card.append(head);

    const segRow = el('div', 'sc-btn-row');
    const segDefs: Array<[CustomerSegment, string, (p: CustomerProfile) => boolean]> = [
      ['all', '全部客户', () => true],
      ['pending', '待发货', p => p.lifecycle === 'pending'],
      ['expiring_soon', '即将到期', p => p.lifecycle === 'expiring_soon'],
      ['active', '活跃付费', p => p.lifecycle === 'active'],
      ['trial', '试用跟进', p => p.lifecycle === 'trial'],
      ['lapsed', '已到期/退款', p => p.lifecycle === 'lapsed' || p.lifecycle === 'refunded' || p.lifecycle === 'revoked'],
    ];
    for (const [key, label, pred] of segDefs) {
      const cnt = profiles.filter(pred).length;
      const btn = el('button', 'btn btn-sm ' + (customerSegment === key ? 'btn-primary' : 'btn-secondary'), `${label} ${cnt}`);
      btn.type = 'button';
      btn.dataset.customerSegment = key;
      btn.addEventListener('click', () => {
        customerSegment = key;
        render();
      });
      segRow.append(btn);
    }
    card.append(segRow);

    const gridHost = el('div', '');
    card.append(gridHost);

    const lifecycleTone = (lc: CustomerLifecycle): string => {
      if (lc === 'pending') return 'warn';
      if (lc === 'expiring_soon') return 'brass';
      if (lc === 'active') return 'ok';
      if (lc === 'trial') return 'info';
      return 'revoked';
    };

    const renderCards = () => {
      gridHost.replaceChildren();
      const pred = segDefs.find(([k]) => k === customerSegment)?.[2] ?? (() => true);
      const filtered = profiles.filter(p => {
        if (!pred(p)) return false;
        if (!customerSearch) return true;
        return [p.name, p.email, p.ownerId, p.highestTier].some(v => v.toLowerCase().includes(customerSearch));
      });
      if (!filtered.length) {
        gridHost.append(el('p', 'sc-card-desc', profiles.length === 0
          ? '还没有客户档案。签发首份授权后，这里会自动沉淀你的核心客户与复购记录。'
          : '没有匹配的客户档案，请调整筛选或关键词。'));
        return;
      }

      const grid = el('div', 'sc-crm-grid');
      for (const p of filtered) {
        const item = el('article', 'sc-crm-card');
        const cHead = el('div', 'sc-crm-head');
        const avatar = el('div', 'sc-avatar', p.initials);
        const info = el('div');
        info.style.flex = '1';
        info.style.minWidth = '0';
        info.append(
          el('strong', '', p.name),
          el('p', 'sc-card-desc', p.email || p.ownerId),
        );
        const statusBadge = el('span', `sc-badge sc-badge--${lifecycleTone(p.lifecycle)}`, p.lifecycleLabel);
        cHead.append(avatar, info, statusBadge);

        const ltvParts = [
          p.cnyNetMinor > 0n ? formatMoney('CNY', p.cnyNetMinor) : '',
          p.usdNetMinor > 0n ? formatMoney('USD', p.usdNetMinor) : '',
        ].filter(Boolean);
        const ltvText = ltvParts.length > 0 ? ltvParts.join(' + ') : '试用 / ¥0';

        const stats = el('div', 'sc-crm-stats');
        const mkStat = (lbl: string, val: string) => {
          const box = el('div', 'sc-crm-stat');
          box.append(el('span', '', lbl), el('strong', '', val));
          return box;
        };
        stats.append(
          mkStat('累计贡献 LTV', ltvText),
          mkStat('在用席位', `${p.activeSeats} 席 · ${p.highestTier.toUpperCase()}`),
          mkStat('证书 / 续费', `${p.totalLicenses} 份 · 续 ${p.renewalCount} 次`),
        );

        const metaLine = el(
          'p',
          'sc-card-desc',
          p.nearestExpiryAt
            ? `最近到期：${fmtDateDay(p.nearestExpiryAt)}${p.remainingDays != null ? `（剩 ${p.remainingDays} 天）` : ''}`
            : '当前无在期限制',
        );

        const btns = el('div', 'sc-btn-row');
        const openBtn = el('button', 'btn btn-primary btn-sm', '360° 档案详情');
        openBtn.type = 'button';
        openBtn.dataset.customerDetail = p.id;
        openBtn.addEventListener('click', () => {
          drawerCustomerId = p.id;
          drawerOrderId = null;
          render();
        });
        const buyBtn = el('button', 'btn btn-secondary btn-sm', '新发 / 增购');
        buyBtn.type = 'button';
        buyBtn.addEventListener('click', () => prefillForCustomer(p));
        btns.append(openBtn, buyBtn);

        item.append(cHead, stats, metaLine, btns);
        grid.append(item);
      }
      gridHost.append(grid);
    };

    searchInput.addEventListener('input', () => {
      customerSearch = searchInput.value.trim().toLowerCase();
      renderCards();
    });
    renderCards();
    parent.append(card);
  }

  function renderInspectorView(parent: HTMLElement, data: AdminOverview): void {
    const card = el('section', 'sc-card sc-card--brass');
    const head = el('div', 'sc-card-head');
    const copy = el('div');
    copy.append(
      el('h3', 'sc-card-title', '离线授权码体检器 · 秒查真伪与归属'),
      el('p', 'sc-card-desc', '客户发来一串 tofu.license.v1.... 询问到期时间或激活异常？直接粘进下方，本地零风险解析载荷并自动交叉核对本机台账与吊销列表。'),
    );
    const tools = el('div', 'sc-btn-row');
    if (data.issued.length > 0) {
      const sampleBtn = el('button', 'btn btn-secondary btn-sm', '填入最新一条授权码');
      sampleBtn.type = 'button';
      sampleBtn.dataset.inspectorFillLatest = 'true';
      sampleBtn.addEventListener('click', () => {
        inspectorInput = data.issued[0].token;
        render();
      });
      tools.append(sampleBtn);
    }
    if (inspectorInput) {
      const clearBtn = el('button', 'btn btn-secondary btn-sm', '清空');
      clearBtn.type = 'button';
      clearBtn.addEventListener('click', () => {
        inspectorInput = '';
        render();
      });
      tools.append(clearBtn);
    }
    head.append(copy, tools);

    const textarea = el('textarea', 'settings-input');
    textarea.rows = 3;
    textarea.placeholder = '粘贴以 tofu.license.v1. 开头的离线授权码…';
    textarea.value = inspectorInput;
    textarea.dataset.tokenInspectorInput = 'true';

    const reportHost = el('div', '');
    reportHost.dataset.tokenInspectorReport = 'true';

    const renderReport = () => {
      reportHost.replaceChildren();
      const report = decodeLicenseToken(inspectorInput, data);
      const toneClass = report.statusTone === 'ok'
        ? 'ok'
        : report.statusTone === 'warn'
          ? 'warn'
          : report.statusTone === 'danger'
            ? 'revoked'
            : 'muted';

      const statusBox = el('div', 'sc-card');
      const sHead = el('div', 'sc-card-head');
      sHead.append(
        el('span', `sc-badge sc-badge--${toneClass}`, report.statusBadge),
        el('span', 'sc-card-desc', report.statusSummary),
      );
      statusBox.append(sHead);

      if (!report.validFormat || !report.payload) {
        if (report.error) statusBox.append(el('p', 'sc-card-desc', report.error));
        reportHost.append(statusBox);
        return;
      }

      const p = report.payload;
      const m = report.matchedRecord;
      const grid = el('div', 'sc-inspector-grid');
      const kv = (label: string, val: string, mono = false) => {
        const box = el('div', 'sc-inspector-kv');
        box.append(el('span', '', label), mono ? el('code', '', val) : el('strong', '', val));
        return box;
      };
      const dispName = p.subject?.display_name || p.subject?.owner_user_id || m?.display_name || m?.owner_user_id || '—';
      const dispEmail = p.subject?.billing_email || m?.billing_email || '';
      grid.append(
        kv('版本档位', String(p.tier ?? m?.tier ?? 'unknown').toUpperCase()),
        kv('客户 / 标识', `${dispName}${dispEmail ? ` (${dispEmail})` : ''}`),
        kv('席位与设备上限', `${p.seats ?? m?.seats ?? 1} 席 · 设备上限 ${p.max_devices ?? m?.max_devices ?? '无硬上限'}`),
        kv('证书号 (License ID)', p.license_id || m?.license_id || '—', true),
        kv('签发 / 到期时间', `${fmtDateDay(p.issued_at ?? m?.issued_at)} → ${fmtDateDay(p.expires_at ?? m?.expires_at)}${report.remainingDays != null ? `（剩 ${report.remainingDays} 天）` : ''}`),
        kv('签发方 / 签名指纹', `${p.issuer || m?.key_id || '—'} · ${report.signaturePreview || '—'}`, true),
      );
      statusBox.append(grid);

      if (report.matchedRecord) {
        const rec = report.matchedRecord;
        const actionRow = el('div', 'sc-btn-row');
        const openOrder = el('button', 'btn btn-primary btn-sm', '打开完整订单抽屉');
        openOrder.type = 'button';
        openOrder.addEventListener('click', () => {
          drawerOrderId = rec.license_id;
          drawerCustomerId = null;
          render();
        });
        const copyZh = el('button', 'btn btn-secondary btn-sm', '复制中文发货话术');
        copyZh.type = 'button';
        copyZh.addEventListener('click', () => { void copyText(buildCustomerDeliveryMessage(rec, 'zh')).then(copied); });
        const revBtn = el('button', 'btn btn-danger-ghost btn-sm', rec.revoked ? '恢复该授权' : '吊销该授权');
        revBtn.type = 'button';
        revBtn.disabled = busy || Boolean(rec.refunded_at);
        revBtn.addEventListener('click', () => { void handleToggleRevoke(rec.license_id, rec.revoked); });
        actionRow.append(openOrder, copyZh, revBtn);
        statusBox.append(actionRow);
      }

      reportHost.append(statusBox);
    };

    textarea.addEventListener('input', () => {
      inspectorInput = textarea.value;
      renderReport();
    });

    card.append(head, textarea, reportHost);
    renderReport();
    parent.append(card);
  }

  function renderDeployView(parent: HTMLElement): void {
    const pubKeys = overview?.trusted_public_keys.join(',') ?? '';

    // 1. Pure-browser 3-step commercial release guide
    const guiCard = el('section', 'sc-card sc-card--brass');
    guiCard.append(
      el('h3', 'sc-card-title', '纯网页 3 步发布商业安装包（零代码、零命令行）'),
      el('p', 'sc-card-desc', '全流程在浏览器里点按钮完成。只有公钥会放进 GitHub，私钥永远只留在你本机电脑。'),
    );
    const steps = el('ol', 'sc-guide-steps');
    for (const text of [
      '在「经营总览 & 发码」页点「一键初始化 Ed25519 签名密钥」（若上方健康栏显示 Ed25519 密钥就绪则已完成）。',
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

    // 2. Launch checklist with live completion progress
    const doneCount = LAUNCH_STEPS.filter(s => checklist[s.id]).length;
    const checkCard = el('section', 'sc-card');
    const checkHead = el('div', 'sc-card-head');
    const checkCopy = el('div');
    checkCopy.append(
      el('h3', 'sc-card-title', '商业化上线与首单清单'),
      el('p', 'sc-card-desc', '勾选进度仅保存在本机浏览器。收款与交付结果以平台和授权台账为准。'),
    );
    checkHead.append(checkCopy, el('span', 'sc-badge ' + (doneCount === LAUNCH_STEPS.length ? 'sc-badge--ok' : 'sc-badge--brass'), `已完成 ${doneCount} / ${LAUNCH_STEPS.length}`));
    const prog = el('div', 'sc-mini-progress');
    const progFill = el('span');
    progFill.style.width = `${(doneCount / LAUNCH_STEPS.length) * 100}%`;
    progFill.style.background = '#dca858';
    prog.append(progFill);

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
    checkCard.append(checkHead, prog, list);
    parent.append(checkCard);

    if (!overview) return;

    // 3. Data Export & Offline Revocation Sync Center
    const exportCard = el('section', 'sc-card');
    exportCard.append(
      el('h3', 'sc-card-title', '财务对账与离线吊销同步'),
      el('p', 'sc-card-desc', '导出不含客户隐私与激活码的纯核款 CSV 对账，或复制当前吊销证书列表供离线节点同步。'),
    );
    const expRow = el('div', 'sc-btn-row');
    const salesBtn = el('button', 'btn btn-secondary btn-sm', '导出核款对账 CSV');
    salesBtn.type = 'button';
    salesBtn.disabled = !overview.issued.some(r => r.payment);
    salesBtn.addEventListener('click', () => downloadCsv(buildSalesCsv(overview!.issued), 'tofu-receipts.csv'));
    const allBtn = el('button', 'btn btn-secondary btn-sm', '导出全量码池 CSV');
    allBtn.type = 'button';
    allBtn.disabled = overview.issued.length === 0;
    allBtn.addEventListener('click', () => downloadCsv(buildCsvExport(overview!.issued), 'tofu-all-issued-licenses.csv'));
    const revJsonBtn = el('button', 'btn btn-secondary btn-sm', `复制吊销列表 JSON (${overview.revoked_ids.length})`);
    revJsonBtn.type = 'button';
    revJsonBtn.addEventListener('click', () => {
      void copyText(JSON.stringify({ revoked_ids: overview!.revoked_ids }, null, 2)).then(copied);
    });
    expRow.append(salesBtn, allBtn, revJsonBtn);
    exportCard.append(expRow);
    parent.append(exportCard);

    if (!canSign(overview)) return;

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

  function renderDrawer(parent: HTMLElement, data: AdminOverview): void {
    if (!drawerOrderId && !drawerCustomerId) return;

    const closeDrawer = () => {
      drawerOrderId = null;
      drawerCustomerId = null;
      render();
    };

    const backdrop = el('div', 'sc-drawer-backdrop');
    backdrop.dataset.studioDrawer = 'true';
    backdrop.tabIndex = -1;
    backdrop.addEventListener('click', e => {
      if (e.target === backdrop) closeDrawer();
    });
    backdrop.addEventListener('keydown', e => {
      if (e.key === 'Escape') closeDrawer();
    });

    const drawer = el('aside', 'sc-drawer');
    drawer.setAttribute('role', 'dialog');
    drawer.setAttribute('aria-modal', 'true');

    if (drawerOrderId) {
      const ledger = subscriptionLedger(data);
      const row = ledger.rows.find(r => r.record.license_id === drawerOrderId);
      if (!row) {
        drawerOrderId = null;
        return;
      }
      const { record, state } = row;
      const channel = inferChannel(record);

      const dHead = el('div', 'sc-drawer-head');
      const hLeft = el('div');
      hLeft.append(
        el('span', 'sc-eyebrow', `${record.tier.toUpperCase()} · ${channel.label}`),
        el('h3', 'sc-card-title', record.display_name || record.owner_user_id),
        el('p', 'sc-card-desc', `${record.order_ref || '未关联订单'} · ${record.license_id}`),
      );
      const closeBtn = el('button', 'btn btn-secondary btn-sm', '关闭 ✕');
      closeBtn.type = 'button';
      closeBtn.dataset.drawerClose = 'true';
      closeBtn.addEventListener('click', closeDrawer);
      dHead.append(hLeft, closeBtn);

      const dBody = el('div', 'sc-drawer-body');

      // License Pass Card inside drawer
      const pass = el('div', 'sc-pass-card');
      const pTop = el('div', 'sc-pass-top');
      pTop.append(
        el('span', 'sc-pass-brand', 'SIGNED LICENSE RECORD'),
        el('span', 'sc-badge ' + (state.active ? 'sc-badge--ok' : 'sc-badge--revoked'), state.label),
      );
      const pMeta = el('div', 'sc-pass-meta');
      const addKv = (k: string, v: string) => {
        const box = el('div', 'sc-pass-kv');
        box.append(el('span', '', k), el('strong', '', v));
        pMeta.append(box);
      };
      addKv('客户邮箱', record.billing_email || '未填写');
      addKv('席位 / 设备', `${record.seats} 席 · 设备上限 ${record.max_devices ?? '无限制'}`);
      addKv('有效期至', `${fmtDateDay(record.expires_at)}${state.remaining != null ? `（剩 ${state.remaining} 天）` : ''}`);
      addKv('实收金额', record.payment ? formatMoney(record.payment.currency, BigInt(record.payment.amount_minor)) : '未记收款（试用/库存）');
      pass.append(pTop, pMeta);
      dBody.append(pass);

      // Lifecycle Timeline
      const tlTitle = el('h4', 'sc-card-title', '生命周期时间轴');
      const tl = el('div', 'sc-timeline');
      const addStep = (title: string, time: string) => {
        const item = el('div', 'sc-timeline-item');
        item.append(el('strong', '', title), el('p', 'sc-card-desc', time));
        tl.append(item);
      };
      addStep('签发离线授权', `${fmtDate(record.issued_at)} · Key ${record.key_id}`);
      if (record.renewed_from) addStep('衔接原证书续期', `原证书：${record.renewed_from}`);
      if (record.delivered_at) addStep('已确认交付买家', fmtDate(record.delivered_at));
      else if (state.pending) addStep('等待交付客户', '请尽快复制下方发货话术发给买家');
      if (record.expires_at) addStep(state.active ? '计划到期时间' : '已过到期时间', fmtDate(record.expires_at));
      if (record.refunded_at) addStep('已记录全额退款并永久吊销', fmtDate(record.refunded_at));
      else if (record.revoked) addStep('当前处于吊销状态', '可随时恢复或同步吊销列表');
      dBody.append(tlTitle, tl);

      // Interactive Outreach Studio
      const msgSection = el('div', 'sc-card');
      msgSection.append(el('h4', 'sc-card-title', '智能沟通话术生成'));
      const msgTabs = el('div', 'sc-btn-row');
      const msgDefs: Array<[OutreachKind, string]> = [
        ['delivery_zh', '中文发货'],
        ['delivery_en', '英文发货'],
        ['renewal_zh', '中文续费提醒'],
        ['renewal_en', '英文续费提醒'],
        ['trial_zh', '试用回访转化'],
      ];
      for (const [k, lbl] of msgDefs) {
        const b = el('button', 'btn btn-sm ' + (drawerOutreach === k ? 'btn-primary' : 'btn-secondary'), lbl);
        b.type = 'button';
        b.addEventListener('click', () => {
          drawerOutreach = k;
          render();
        });
        msgTabs.append(b);
      }
      const msgText = drawerOutreach === 'delivery_zh'
        ? buildCustomerDeliveryMessage(record, 'zh')
        : drawerOutreach === 'delivery_en'
          ? buildCustomerDeliveryMessage(record, 'en')
          : drawerOutreach === 'renewal_zh'
            ? buildRenewalReminderMessage(record, state.remaining, 'zh')
            : drawerOutreach === 'renewal_en'
              ? buildRenewalReminderMessage(record, state.remaining, 'en')
              : buildTrialConversionMessage(record, state.remaining);
      const msgArea = el('textarea', 'sc-msg-box');
      msgArea.readOnly = true;
      msgArea.value = msgText;
      const copyMsgBtn = el('button', 'btn btn-primary btn-sm', '一键复制当前话术');
      copyMsgBtn.type = 'button';
      copyMsgBtn.addEventListener('click', () => { void copyText(msgArea.value).then(copied); });
      const copyTokenBtn = el('button', 'btn btn-secondary btn-sm', '仅复制授权码');
      copyTokenBtn.type = 'button';
      copyTokenBtn.addEventListener('click', () => { void copyText(record.token).then(copied); });
      const msgActions = el('div', 'sc-btn-row');
      msgActions.append(copyMsgBtn, copyTokenBtn);
      msgSection.append(msgTabs, msgArea, msgActions);
      dBody.append(msgSection);

      // Direct Operational Controls
      const ops = el('div', 'sc-btn-row');
      if (state.pending) {
        const deliv = el('button', 'btn btn-emerald btn-sm', '确认已交付');
        deliv.type = 'button';
        deliv.disabled = busy;
        deliv.addEventListener('click', () => { void fulfill(record, 'delivered'); });
        ops.append(deliv);
      }
      if (state.canRenew) {
        const renewBtn = el('button', 'btn btn-primary btn-sm', '发起续期');
        renewBtn.type = 'button';
        renewBtn.disabled = busy;
        renewBtn.addEventListener('click', () => startRenewal(record));
        ops.append(renewBtn);
      }
      if (!record.refunded_at) {
        const revBtn = el('button', 'btn btn-danger-ghost btn-sm', record.revoked ? '恢复授权' : '吊销授权');
        revBtn.type = 'button';
        revBtn.disabled = busy;
        revBtn.addEventListener('click', () => { void handleToggleRevoke(record.license_id, record.revoked); });
        ops.append(revBtn);
      }
      dBody.append(ops);
      drawer.append(dHead, dBody);
    } else if (drawerCustomerId) {
      const profiles = buildCustomerProfiles(data);
      const profile = profiles.find(p => p.id === drawerCustomerId);
      if (!profile) {
        drawerCustomerId = null;
        return;
      }

      const dHead = el('div', 'sc-drawer-head');
      const hLeft = el('div');
      hLeft.append(
        el('span', 'sc-eyebrow', `CUSTOMER 360° · ${profile.highestTier.toUpperCase()}`),
        el('h3', 'sc-card-title', profile.name),
        el('p', 'sc-card-desc', profile.email || profile.ownerId),
      );
      const closeBtn = el('button', 'btn btn-secondary btn-sm', '关闭 ✕');
      closeBtn.type = 'button';
      closeBtn.dataset.drawerClose = 'true';
      closeBtn.addEventListener('click', closeDrawer);
      dHead.append(hLeft, closeBtn);

      const dBody = el('div', 'sc-drawer-body');
      const ltvParts = [
        profile.cnyNetMinor > 0n ? formatMoney('CNY', profile.cnyNetMinor) : '',
        profile.usdNetMinor > 0n ? formatMoney('USD', profile.usdNetMinor) : '',
      ].filter(Boolean);

      const stats = el('div', 'sc-crm-stats');
      for (const [k, v] of [
        ['累计净贡献', ltvParts.join(' + ') || '¥0.00'],
        ['当前在用席位', `${profile.activeSeats} 席`],
        ['历史证书/续费', `${profile.totalLicenses} 份 / ${profile.renewalCount} 次`],
      ]) {
        const box = el('div', 'sc-crm-stat');
        box.append(el('span', '', k), el('strong', '', v));
        stats.append(box);
      }

      const topActions = el('div', 'sc-btn-row');
      const addOrderBtn = el('button', 'btn btn-primary btn-sm', '为此客户新发一笔授权');
      addOrderBtn.type = 'button';
      addOrderBtn.addEventListener('click', () => prefillForCustomer(profile));
      topActions.append(addOrderBtn);
      dBody.append(stats, topActions, el('h4', 'sc-card-title', `历史授权记录 (${profile.records.length})`));

      for (const { record, state } of profile.records) {
        const rowCard = el('div', 'sc-card');
        const rHead = el('div', 'sc-card-head');
        const rCopy = el('div');
        rCopy.append(
          el('strong', '', `${record.order_ref || '未关联订单'} · ${record.tier.toUpperCase()} (${record.seats} 席)`),
          el('p', 'sc-card-desc', `${record.license_id} · 签发 ${fmtDateDay(record.issued_at)} · 到期 ${fmtDateDay(record.expires_at)}`),
        );
        rHead.append(rCopy, el('span', 'sc-badge ' + (state.active ? 'sc-badge--ok' : 'sc-badge--revoked'), state.label));
        const rBtns = el('div', 'sc-btn-row');
        const inspect = el('button', 'btn btn-secondary btn-sm', '查看证书与话术');
        inspect.type = 'button';
        inspect.addEventListener('click', () => {
          drawerCustomerId = null;
          drawerOrderId = record.license_id;
          render();
        });
        rBtns.append(inspect);
        if (state.canRenew) {
          const rn = el('button', 'btn btn-primary btn-sm', '续期');
          rn.type = 'button';
          rn.addEventListener('click', () => startRenewal(record));
          rBtns.append(rn);
        }
        rowCard.append(rHead, rBtns);
        dBody.append(rowCard);
      }

      drawer.append(dHead, dBody);
    }

    backdrop.append(drawer);
    parent.append(backdrop);
  }

  function render(): void {
    container.replaceChildren();
    if (!overview) {
      if (blocked) renderBlockedPanel();
      return;
    }

    const ledger = subscriptionLedger(overview);
    const customers = buildCustomerProfiles(overview);
    const fin = computeFinancialSummary(overview);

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
      { id: 'orders', label: '订单台账', count: ledger.counts.pending > 0 ? ledger.counts.pending : overview.issued.length, urgent: ledger.counts.pending > 0 },
      { id: 'customers', label: '客户档案', count: customers.length },
      { id: 'inspector', label: '授权体检' },
      { id: 'deploy', label: '发布与安全' },
    ];
    for (const tDef of tabDefs) {
      const btn = el('button', 'btn btn-sm', '');
      btn.type = 'button';
      btn.dataset.active = String(activeSubTab === tDef.id);
      btn.dataset.studioSubtab = tDef.id;
      btn.append(doc.createTextNode(tDef.label));
      if (tDef.count != null && tDef.count > 0) {
        const pill = el('span', 'sc-tab-pill' + (tDef.urgent ? ' sc-tab-pill--urgent' : ''), tDef.urgent ? `${tDef.count} 待发` : String(tDef.count));
        btn.append(pill);
      }
      btn.addEventListener('click', () => {
        confirmation = null;
        activeSubTab = tDef.id;
        render();
      });
      tabs.append(btn);
    }

    rightHeader.append(tabs);
    header.append(titleWrap, rightHeader);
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
    } else if (activeSubTab === 'customers') {
      renderCustomersView(wrap, overview);
    } else if (activeSubTab === 'inspector') {
      renderInspectorView(wrap, overview);
    } else {
      renderDeployView(wrap);
    }

    renderDrawer(wrap, overview);
    container.append(wrap);
  }

  function openOrders(): void {
    confirmation = null;
    activeSubTab = 'orders';
    render();
  }

  return { refresh, openOrders, expireSession };
}
