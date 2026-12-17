/** Zero-code Commercial Operations & License Issuer Console for `/admin`.
 *
 * Talks exclusively to the pure-Rust `/api/v4/licensing/admin/*` endpoints on
 * `tofu-front-host` (enforced fail-closed with `admin` scope). Gives a solo
 * indie founder a complete click-only workflow: initialize Ed25519 keys,
 * mint single or batch Pro/Lab/Trial licenses, copy bilingual customer delivery
 * messages, export CSV code pools for Afdian/Gumroad/Paddle, reconcile paid orders,
 * revoke/restore keys, and walk through the zero-code launch checklist.
 */

import { apiTransport, ApiError } from '../api/transport';

import { createButton, createField } from '../ui';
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
  const missing = payments.filter(p => p.cost_minor == null).length;
  const cost = payments.reduce((sum, p) => sum + BigInt(p.cost_minor ?? 0), 0n);
  return [`${currency} 累计收款 · ${payments.length} 单`, money(currency, gross),
    missing ? `${missing} 单未录入成本` : `扣除已录成本后 ${money(currency, gross - cost)}`];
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
  issuer: IssuerPublicSummary | null;
  trusted_public_keys: string[];
  revoked_ids: string[];
  stats: AdminStats;
  issued: IssuedLicenseRecord[];
}

export interface AdminMintPayload {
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
  mint(payload: AdminMintPayload | { afdian_order: string }): Promise<AdminMintResult>;
  revoke(licenseId: string): Promise<AdminOverview>;
  unrevoke(licenseId: string): Promise<AdminOverview>;
}

const CHECKLIST_STORAGE_KEY = 'tofu.studio.launch_checklist.v1';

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
    title: '1. 初始化并冷备份 Ed25519 商业签名密钥',
    detail: '在左侧「发码台」点击一键初始化，仅在对外商业发行包中注入 TOFU_LICENSE_PUBLIC_KEYS；你本机源码自建环境始终保持「自建完整版」不受限。私钥 data/licensing/issuer_key.json 务必离线加密备份。',
  },
  {
    id: 'site',
    title: '2. 上线双语产品页与 1 页高校采购说明书（$0/月）',
    detail: '通过 GitHub Pages 或 Cloudflare Pages（国内访问快）部署 site/index.html 与课题组采购页 site/lab-brief.html，清晰承接个人 ToC 与高校/企业 ToB 流量。',
  },
  {
    id: 'checkout',
    title: '3. 上架 Pro 早鸟年卡',
    detail: '配置爱发电商品、商家查单凭据和官网商品链接。先用测试订单复核商品与金额，核款后发码，有效期从签发时起算。',
  },
  {
    id: 'video',
    title: '4. 发布强对比实测视频（小红书 / B站 / 知乎 / X）',
    detail: '重点打两条高转化内容：1）微信遥控 2D 虚拟办公室本地干活（破圈引流）；2）裸模型编造引文 vs ToFu 引文核验与答辩 PPT 交付（精准转化硕博与课题组）。',
  },
  {
    id: 'pilot',
    title: '5. 发出 3 份高校课题组 14 天内网试用包（首笔 ¥19,800 ToB 年单）',
    detail: '选「课题组 14 天试用」一键签发 25 席离线试用码，连同 site/lab-brief.html 打印的 1 页科研经费采购说明书发给高校导师/博士生，按校方流程确认预算与验收。',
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
    return new Date(ts * 1000).toLocaleDateString('zh-CN');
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
  const lines = ['order_ref,source,issued_at_unix,tier,seats,currency,amount_minor,cost_minor,revoked'];
  for (const r of records) {
    if (!r.payment) continue;
    lines.push([r.order_ref, r.payment_source, r.issued_at, r.tier, r.seats,
      r.payment.currency, r.payment.amount_minor, r.payment.cost_minor, r.revoked].map(csvCell).join(','));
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
  let lastMinted: IssuedLicenseRecord[] = [];
  let activeSubTab: 'issuer' | 'deploy' = 'issuer';
  let activePreset: MintPreset = MINT_PRESETS[0];
  let searchQuery = '';
  let notice: { tone: 'ok' | 'error'; text: string } | null = null;
  let busy = false;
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

  async function refresh(): Promise<boolean> {
    try {
      overview = await ports.overview();
      if (overview.issuer) {
        checklist.key = true;
        saveChecklist(checklist);
      }
      render();
      return true;
    } catch {
      return false;
    }
  }

  async function handleInitKey(rotate: boolean): Promise<void> {
    if (busy) return;
    busy = true;
    render();
    try {
      const key = await ports.initKey(rotate);
      overview = await ports.overview();
      checklist.key = true;
      saveChecklist(checklist);
      notice = {
        tone: 'ok',
        text: rotate
          ? `已轮换签名密钥（${key.key_id}）。发行包请同时配置新旧公钥。`
          : `已初始化 Ed25519 签名密钥（ID: ${key.key_id}）。请核对发行包公钥配置。`,
      };
    } catch (error: unknown) {
      notice = {
        tone: 'error',
        text: error instanceof ApiError ? error.message : error instanceof Error ? error.message : '初始化失败',
      };
    } finally {
      busy = false;
      render();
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
    const count = Number(fd.get('count'));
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
      await issue({
        payment,
        tier,
        owner_prefix: ownerPrefix,
        display_name: displayName || undefined,
        billing_email: billingEmail || undefined,
        seats,
        days: days > 0 ? days : undefined,
        grace_days: activePreset.id === 'lab_pilot' ? 0 : 7,
        order_ref: orderRef || undefined,
        note: note || undefined,
        count,
      });
    } catch (error) {
      setNotice('error', error instanceof Error ? error.message : '请检查核款信息。');
    }
  }

  async function issue(payload: Parameters<StudioConsolePorts['mint']>[0]): Promise<void> {
    if (busy) return;
    busy = true;
    lastMinted = [];
    notice = null;
    render();
    try {
      const result = await ports.mint(payload);
      lastMinted = result.minted;
      draft = null;
      orderNumber = '';
      notice = { tone: 'ok', text: `已签发 ${result.minted.length} 份授权。请通过已核实的原订单渠道交付。` };
      try { overview = await ports.overview(); } catch {
        notice = { tone: 'error', text: '授权已签发，台账刷新失败。请保留本次授权，刷新后核对，勿重复发码。' };
      }
    } catch (error) {
      notice = { tone: 'error', text: error instanceof Error ? error.message : '签发失败，请先查台账再重试。' };
    } finally {
      busy = false;
      render();
    }
  }

  async function handleToggleRevoke(licenseId: string, currentlyRevoked: boolean): Promise<void> {
    if (busy) return;
    busy = true;
    render();
    try {
      overview = currentlyRevoked
        ? await ports.unrevoke(licenseId)
        : await ports.revoke(licenseId);
      lastMinted = [];
      notice = {
        tone: 'ok',
        text: currentlyRevoked ? `已恢复授权 ${licenseId}` : `已吊销授权 ${licenseId}。离线客户需同步吊销列表，退款须在原渠道处理。`,
      };
    } catch (error: unknown) {
      notice = {
        tone: 'error',
        text: error instanceof Error ? error.message : '操作失败',
      };
    } finally {
      busy = false;
      render();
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
      ['累计签发 / 已吊销', `${data.stats.total_issued} / $${data.stats.revoked_count}`, '含试用与未售授权'],
    ];
    for (const [label, val, sub] of kpis) {
      const box = el('div', 'sc-kpi');
      box.append(el('span', 'sc-kpi-label', label), el('strong', 'sc-kpi-value', val), el('small', 'sc-kpi-sub', sub));
      kpiRow.append(box);
    }
    parent.append(kpiRow, el('p', 'sc-card-desc', '收款仅统计签发时经核实的订单。金额按原币累计，未扣退款和税费。授权吊销与退款分别处理。'));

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
          ? `当前签发密钥 ID：${data.issuer.key_id} · ${data.trusted_public_keys.includes(data.issuer.public_key_b64) ? "本机信任此密钥" : "本机只信任发行包指定的其他公钥"}`
          : '首次使用请点右侧「一键初始化密钥」—— 零命令行，私钥仅存于本机 0600 权限文件。',
      ),
    );
    const keyActions = el('div', 'sc-btn-row');
    if (!data.issuer) {
      const initBtn = el('button', 'btn btn-primary', '一键初始化 Ed25519 签名密钥');
      initBtn.type = 'button';
      initBtn.disabled = busy;
      initBtn.dataset.studioInitKey = 'true';
      initBtn.addEventListener('click', () => { void handleInitKey(false); });
      keyActions.append(initBtn);
    } else {
      const copyPub = el('button', 'btn btn-secondary btn-sm', '复制发行包公钥配置');
      copyPub.type = 'button';
      copyPub.addEventListener('click', () => {
        const envLine = `TOFU_LICENSE_PUBLIC_KEYS=${data.trusted_public_keys.join(',')}`;
        void copyText(envLine).then(copied);
      });
      const rotateBtn = el('button', 'btn btn-secondary btn-sm', '安全轮换密钥');
      rotateBtn.type = 'button';
      rotateBtn.disabled = busy;
      rotateBtn.addEventListener('click', () => { void handleInitKey(true); });
      keyActions.append(copyPub, rotateBtn);
    }
    keyHead.append(keyCopy, keyActions);
    keyCard.append(keyHead);
    if (data.issuer) {
      const pubBox = el('code', 'sc-key-preview', `TOFU_LICENSE_PUBLIC_KEYS=${data.trusted_public_keys.join(',')}`);
      keyCard.append(pubBox);
    }
    parent.append(keyCard);

    const verify = el('form', 'sc-card');
    const order = createField({ label: '爱发电订单号', value: orderNumber, required: true }, doc);
    const number = order.control as HTMLInputElement;
    number.name = 'afdian_order';
    number.inputMode = 'numeric';
    number.pattern = '[0-9]+';
    number.required = true;
    number.classList.add('settings-input');
    const check = createButton({ label: busy ? '处理中…' : '查单并签发 Pro 年卡', type: 'submit',
      variant: 'primary', disabled: busy || !data.issuer }, doc);
    check.classList.add('btn', 'btn-primary');
    check.dataset.verifyAfdian = 'true';
    const controls = el('div', 'sc-btn-row');
    controls.append(order.el, check);
    verify.append(el('h3', 'sc-card-title', '爱发电 · 核款发货'),
      el('p', 'sc-card-desc', `仅限已配置的 ¥${pro.earlyBirdCny} 早鸟年卡商品。核对成功后签发 1 份 365 天授权，请在原订单渠道回复买家。配置说明见部署手册。`), controls);
    verify.addEventListener('submit', event => {
      event.preventDefault();
      orderNumber = number.value.trim();
      void issue({ afdian_order: orderNumber });
    });
    parent.append(verify);

    // Manual orders and unpaid inventory.
    const mintCard = el('section', 'sc-card');
    mintCard.append(
      el('h3', 'sc-card-title', '手动核款与试用'),
      el('p', 'sc-card-desc', '先在原渠道核实到账。试用或库存请留空币种、实收与成本。有效期从签发日计算。'),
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
    mintCard.append(presetRow);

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
        input.min = name === 'days' ? '0' : '1';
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
      addField('days', '有效天数（0=永久）', String(activePreset.days), 'number'),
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
    const submitBtn = el('button', 'btn btn-primary', data.issuer ? '立即签发离线授权码' : '请先在上方初始化密钥');
    submitBtn.type = 'submit';
    submitBtn.disabled = busy || !data.issuer;
    submitBtn.dataset.studioMintSubmit = 'true';
    submitRow.append(submitBtn);

    form.append(grid, submitRow);
    if (draft) for (const [name, value] of draft) {
      const field = form.elements.namedItem(name);
      if (field instanceof HTMLInputElement || field instanceof HTMLSelectElement) field.value = String(value);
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

    // 4. Issued Ledger Table
    const ledgerCard = el('section', 'sc-card');
    const ledgerHead = el('div', 'sc-card-head');
    ledgerHead.append(el('h3', 'sc-card-title', `已签发客户台账 (${data.issued.length})`));
    const ledgerTools = el('div', 'sc-btn-row');
    const search = el('input', 'settings-input');
    search.type = 'search';
    search.placeholder = '按客户名 / 邮箱 / 订单号 / 证书号搜索…';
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

    const matches = el('div', '');
    ledgerCard.append(matches);
    const renderMatches = () => {
      matches.replaceChildren();
      const filtered = data.issued.filter(item => {
        if (!searchQuery) return true;
        return [item.license_id, item.display_name, item.billing_email, item.order_ref, item.note, item.tier]
          .filter(Boolean)
          .some(v => String(v).toLowerCase().includes(searchQuery));
      });

      if (!filtered.length) {
        matches.append(el('p', 'sc-card-desc', '暂无匹配记录 — 在上方点一次「立即签发离线授权码」即可看到第一笔客户证书。'));
      } else {
        const table = el('table', 'settings-table');
        const thead = doc.createElement('thead');
        thead.innerHTML = '<tr><th>证书 / 档位</th><th>客户与订单</th><th>席位与有效期</th><th>状态</th><th>操作</th></tr>';
        const tbody = doc.createElement('tbody');
        for (const item of filtered.slice(0, 50)) {
          const tr = doc.createElement('tr');
          const td1 = doc.createElement('td');
          td1.append(el('strong', '', item.tier.toUpperCase()), doc.createElement('br'), el('code', '', item.license_id));
          const td2 = doc.createElement('td');
          td2.textContent = [item.display_name || item.owner_user_id, item.billing_email, item.order_ref,
            item.payment && `${item.payment_source === 'afdian' ? '爱发电' : '人工核款'} ${money(item.payment.currency, BigInt(item.payment.amount_minor))}`].filter(Boolean).join(' · ');
          const td3 = doc.createElement('td');
          td3.textContent = `${item.seats} 席 · 至 ${fmtDate(item.expires_at)}`;
          const td4 = doc.createElement('td');
          const now = Date.now() / 1000;
          const status = item.revoked ? '已吊销' : item.expires_at && now > item.expires_at
            ? item.grace_until && now <= item.grace_until ? '宽限期' : '已过期' : '生效中';
          const badge = el('span', item.revoked ? 'sc-badge sc-badge--revoked' : 'sc-badge sc-badge--ok', status);
          td4.append(badge);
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
          cpBtn.disabled = msgBtn.disabled = status !== '生效中';
          rowBtns.append(cpBtn, msgBtn, revBtn);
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
    const pubKeys = overview?.trusted_public_keys.join(',') || '<请先在发码台一键初始化密钥>';

    const checkCard = el('section', 'sc-card sc-card--brass');
    checkCard.append(
      el('h3', 'sc-card-title', '零代码 5 步上线清单（点完即可开卖）'),
      el('p', 'sc-card-desc', '全程不需要写一行代码，每做完一步打勾即可，进度保存在本机浏览器。'),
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

    const envCard = el('section', 'sc-card');
    const envHead = el('div', 'sc-card-head');
    envHead.append(el('h3', 'sc-card-title', '一键部署配置（已自动填入你的真实公钥）'));
    const envContent = [
      '# 写入 deploy/.env 后运行：docker compose -f deploy/docker-compose.commercial.yml up -d',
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
    if (!overview) return;

    const wrap = el('div', 'sc-root');
    const header = el('div', 'sc-header');
    const titleWrap = el('div');
    titleWrap.append(
      el('span', 'sc-eyebrow', 'TOFU STUDIO · OWNER COMMERCIAL CONSOLE'),
      el('h2', 'sc-title', 'ToFu Studio 零代码发码与上线控制台'),
    );
    const tabs = el('div', 'sc-subtabs');
    for (const [id, label] of [['issuer', '发码与客户台'], ['deploy', '零代码上线与部署']] as const) {
      const btn = el('button', 'btn btn-sm', label);
      btn.type = 'button';
      btn.dataset.active = String(activeSubTab === id);
      btn.dataset.studioSubtab = id;
      btn.addEventListener('click', () => {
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

    if (activeSubTab === 'issuer') {
      renderIssuerView(wrap);
    } else {
      renderDeployView(wrap);
    }
    container.append(wrap);
  }

  return { refresh };
}
