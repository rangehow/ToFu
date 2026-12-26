/**
 * Shared types, commercial offer presets, formatters, CSV/delivery builders,
 * and view context contract for the ToFu Studio Admin Console.
 */
import type { IssuerPreflight } from '../preflight';
import type { Fulfillment, OrderFilter } from '../subscriptions';
import type { CustomerProfile, TrendMetric, TrendRange } from '../analytics';
import { apiTransport } from '../../api/transport';
import offers from '../../../../contracts/commercial_offers_v1.json';
import { isRecord } from '../../core/value-guards';
import { readBrowserStorageJson } from '../../core/browser-storage';

export const GITHUB_VARIABLES_URL = 'https://github.com/rangehow/ToFu/settings/variables/actions';
export const GITHUB_DESKTOP_WORKFLOW_URL = 'https://github.com/rangehow/ToFu/actions/workflows/desktop.yml';
export const GITHUB_RELEASES_NEW_URL = 'https://github.com/rangehow/ToFu/releases/new';

export interface Payment {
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

export function minorUnits(input: string): number {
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

export interface MintPreset {
  id: string;
  label: string;
  badge: string;
  tier: 'pro' | 'lab' | 'enterprise';
  seats: number;
  days: number;
  ownerPrefix: string;
  note: string;
}

export interface QuickOrderPreset {
  id: string;
  label: string;
  presetId: string;
  currency: '' | 'CNY' | 'USD';
  amount: string;
  orderPrefix: string;
  note: string;
}

export const proOffer = offers.plans.find(p => p.tier === 'pro') ?? offers.plans[0];
const labOffer = offers.plans.find(p => p.tier === 'lab') ?? offers.plans[0];

export const MINT_PRESETS: readonly MintPreset[] = proOffer && labOffer ? [
  {
    id: 'pro_earlybird',
    label: 'Pro 早鸟年卡',
    badge: `¥${proOffer.earlyBirdCny} / $${proOffer.earlyBirdUsd} · 365天`,
    tier: 'pro',
    seats: 1,
    days: 365,
    ownerPrefix: 'pro_earlybird',
    note: 'Early Bird Annual Pro',
  },
  {
    id: 'pro_annual',
    label: 'Pro 标准年卡',
    badge: `¥${proOffer.priceCnyYearly} / $${proOffer.priceUsdYearly} · 365天`,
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
    badge: `¥${proOffer.priceCnyMonthly} / $${proOffer.priceUsdMonthly} · 30天`,
    tier: 'pro',
    seats: 1,
    days: 30,
    ownerPrefix: 'pro_monthly',
    note: 'Monthly Pro Studio',
  },
  {
    id: 'lab_annual',
    label: '高校课题组版',
    badge: `¥${labOffer.priceCnyYearly} / $${labOffer.priceUsdYearly} · ${labOffer.seats}席`,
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

export const QUICK_ORDERS: readonly QuickOrderPreset[] = proOffer && labOffer ? [
  {
    id: 'wx_early',
    label: `微信/支付宝 · ¥${proOffer.earlyBirdCny} 早鸟年卡`,
    presetId: 'pro_earlybird',
    currency: 'CNY',
    amount: `${proOffer.earlyBirdCny}.00`,
    orderPrefix: 'WX',
    note: '微信/支付宝直连 · 早鸟年卡',
  },
  {
    id: 'mor_early',
    label: `海外 MoR · $${proOffer.earlyBirdUsd} 早鸟年卡`,
    presetId: 'pro_earlybird',
    currency: 'USD',
    amount: `${proOffer.earlyBirdUsd}.00`,
    orderPrefix: 'MOR',
    note: 'Overseas MoR (Creem/Lemon Squeezy/Paddle)',
  },
  {
    id: 'wx_monthly',
    label: `微信/支付宝 · ¥${proOffer.priceCnyMonthly} 月卡`,
    presetId: 'pro_monthly',
    currency: 'CNY',
    amount: `${proOffer.priceCnyMonthly}.00`,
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
    label: `高校课题组 · ¥${labOffer.priceCnyYearly.toLocaleString('en-US')} 年包`,
    presetId: 'lab_annual',
    currency: 'CNY',
    amount: `${labOffer.priceCnyYearly}.00`,
    orderPrefix: 'LAB',
    note: '高校课题组对公年包 (25 席)',
  },
] : [];

export const LAUNCH_STEPS = [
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

export function makeOrderRef(prefix: string): string {
  const now = new Date();
  const pad = (n: number) => String(n).padStart(2, '0');
  const stamp = `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`;
  return `${prefix}-${stamp}`;
}

export function defaultPorts(): StudioConsolePorts {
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

export function fmtDate(ts?: number | null): string {
  if (!ts) return '永久';
  try {
    return new Date(ts * 1000).toISOString().replace('T', ' ').replace('.000Z', ' UTC');
  } catch {
    return String(ts);
  }
}

export function fmtDateDay(ts?: number | null): string {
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

export function loadChecklist(): Record<string, boolean> {
  return readBrowserStorageJson<Record<string, boolean>>(
    CHECKLIST_STORAGE_KEY,
    {},
    (v): v is Record<string, boolean> => isRecord(v),
  );
}

export function saveChecklist(map: Record<string, boolean>): void {
  try {
    window.localStorage.setItem(CHECKLIST_STORAGE_KEY, JSON.stringify(map));
  } catch {
    // ignore
  }
}

export type SubTab = 'issuer' | 'orders' | 'customers' | 'inspector' | 'deploy';
export type SortMode = 'newest' | 'expiring' | 'amount';
export type OutreachKind = 'delivery_zh' | 'delivery_en' | 'renewal_zh' | 'renewal_en' | 'trial_zh';
export type CustomerSegment = 'all' | 'pending' | 'expiring_soon' | 'active' | 'trial' | 'lapsed';

export interface StudioConsoleState {
  overview: AdminOverview | null;
  blocked: string;
  blockedCode: string;
  authState: AuthModeStatus | null;
  setupNotice: { tone: 'ok' | 'error'; text: string } | null;
  setupBusy: boolean;
  lastMinted: IssuedLicenseRecord[];
  activeSubTab: SubTab;
  renewal: IssuedLicenseRecord | null;
  filter: OrderFilter;
  sortMode: SortMode;
  trendRange: TrendRange;
  trendMetric: TrendMetric;
  customerSegment: CustomerSegment;
  customerSearch: string;
  inspectorInput: string;
  drawerOrderId: string | null;
  drawerCustomerId: string | null;
  drawerOutreach: OutreachKind;
  smartPasteFeedback: string;
  confirmation: { record: IssuedLicenseRecord; action: Fulfillment } | null;
  activePreset: MintPreset;
  searchQuery: string;
  notice: { tone: 'ok' | 'error'; text: string } | null;
  busy: boolean;
  checklist: Record<string, boolean>;
  draft: FormData | null;
  orderNumber: string;
}

export interface StudioConsoleContext {
  readonly doc: Document;
  readonly container: HTMLElement;
  readonly ports: StudioConsolePorts;
  readonly state: StudioConsoleState;
  el<K extends keyof HTMLElementTagNameMap>(tag: K, className?: string, text?: string): HTMLElementTagNameMap[K];
  externalLink(href: string, label: string, className?: string): HTMLAnchorElement;
  downloadCsv(csv: string, filename: string): void;
  copied(ok: boolean): void;
  setNotice(tone: 'ok' | 'error' | null, text?: string): void;
  render(): void;
  goToLogin(): void;
  refresh(): Promise<boolean>;
  recheck(): Promise<void>;
  handleInlineLogin(form: HTMLFormElement): Promise<void>;
  handleSaveCredentials(form: HTMLFormElement, thenEnablePrivate: boolean): Promise<void>;
  handleInitKey(rotate: boolean): Promise<void>;
  handleMintSubmit(form: HTMLFormElement): Promise<void>;
  issue(payload: AdminMintPayload | { afdian_order: string; renew_license_id?: string }): Promise<void>;
  handleToggleRevoke(licenseId: string, currentlyRevoked: boolean): Promise<void>;
  fulfill(record: IssuedLicenseRecord, action: Fulfillment): Promise<void>;
  startRenewal(item: IssuedLicenseRecord): void;
  prefillForCustomer(profile: CustomerProfile): void;
  registerDrawerCleanup(cleanup: (() => void) | null): void;
}
