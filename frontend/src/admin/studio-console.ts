/** Zero-code Commercial Operations & License Issuer Console for `/admin`.
 *
 * Talks exclusively to the pure-Rust `/api/v4/licensing/admin/*` endpoints on
 * `tofu-front-host` (enforced fail-closed with `admin` scope). Gives a solo
 * indie founder a complete click-only workflow: initialize Ed25519 keys,
 * mint single or batch Pro/Lab/Trial licenses, copy bilingual customer delivery
 * messages, export CSV code pools for Afdian/Gumroad/Paddle, inspect ARR KPIs,
 * revoke/restore keys, and walk through the zero-code launch checklist.
 */

import { apiTransport, ApiError } from '../api/transport';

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
}

export interface AdminMintResult {
  key_id: string;
  public_key_b64: string;
  minted: IssuedLicenseRecord[];
}

export interface StudioConsolePorts {
  overview(): Promise<AdminOverview>;
  initKey(rotate?: boolean): Promise<IssuerPublicSummary>;
  mint(payload: AdminMintPayload): Promise<AdminMintResult>;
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

const MINT_PRESETS: readonly MintPreset[] = [
  {
    id: 'pro_earlybird',
    label: 'Pro 早鸟年卡',
    badge: '¥199 / $99 · 365天',
    tier: 'pro',
    seats: 1,
    days: 365,
    ownerPrefix: 'pro_earlybird',
    note: 'Early Bird Annual Pro (China/Global)',
  },
  {
    id: 'pro_monthly',
    label: 'Pro 省心月卡',
    badge: '¥39 / $19 · 30天',
    tier: 'pro',
    seats: 1,
    days: 30,
    ownerPrefix: 'pro_monthly',
    note: 'Monthly Pro Studio',
  },
  {
    id: 'lab_annual',
    label: '高校课题组版',
    badge: '¥19,800 / $2,900 · 25席',
    tier: 'lab',
    seats: 25,
    days: 365,
    ownerPrefix: 'lab_annual',
    note: 'Research Lab 25-seat Annual (Direct Procurement)',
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
    badge: '¥58,000 / $8,900 · 50席',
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
    title: '3. 接通国内 ToC 收单（¥19/¥49 冲刺加油包 + ¥199 早鸟年卡）',
    detail: '使用「批量签发 50 个早鸟码」→「导出 CSV 码池」接入爱发电/微信小店自动发货；并用钱包兑换码上架 ¥19/¥49 论文与交付冲刺包完成首单破冰。',
  },
  {
    id: 'video',
    title: '4. 发布强对比实测视频（小红书 / B站 / 知乎 / X）',
    detail: '重点打两条高转化内容：1）微信遥控 2D 虚拟办公室本地干活（破圈引流）；2）裸模型编造引文 vs ToFu 零幻觉论文/答辩 PPT 交付（精准转化硕博与课题组）。',
  },
  {
    id: 'pilot',
    title: '5. 发出 3 份高校课题组 14 天内网试用包（首笔 ¥19,800 ToB 年单）',
    detail: '选「课题组 14 天试用」一键签发 25 席离线试用码，连同 site/lab-brief.html 打印的 1 页科研经费采购说明书发给高校导师/博士生，卡在课题组免招标直采线内快速成单。',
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
    '激活步骤（10 秒完成）：',
    '1. 打开 ToFu Studio → 左下角「设置」→「版本与授权」；',
    '2. 将上方授权码完整粘贴到激活框并点击「激活离线授权」即可立即解锁全部无水印导出与多机能力；',
    `3. 席位：${record.seats} | 证书号：${record.license_id} | 有效期至：${fmtDate(record.expires_at)}`,
    '',
    '部署或使用中有任何问题随时直接找我！',
  ].join('\n');
}

export function buildCsvExport(records: readonly IssuedLicenseRecord[]): string {
  const header = ['license_id', 'tier', 'seats', 'owner_user_id', 'billing_email', 'order_ref', 'expires_at', 'token'];
  const escape = (v: unknown) => `"${String(v ?? '').replace(/"/g, '""')}"`;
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
    ].map(escape).join(','));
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

  function downloadCsv(records: readonly IssuedLicenseRecord[], filename: string): void {
    const csv = buildCsvExport(records);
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
          ? `已轮换 Ed25519 密钥（新 ID: ${key.key_id}），历史授权码仍然保持有效。`
          : `已初始化 Ed25519 签名密钥（ID: ${key.key_id}），公钥已自动生效，现在可以直接发码！`,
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
    const tier = (String(fd.get('tier') || 'pro') as 'pro' | 'lab' | 'enterprise');
    const ownerPrefix = String(fd.get('owner_prefix') || 'customer').trim() || 'customer';
    const displayName = String(fd.get('display_name') || '').trim();
    const billingEmail = String(fd.get('billing_email') || '').trim();
    const orderRef = String(fd.get('order_ref') || '').trim();
    const note = String(fd.get('note') || '').trim();
    const seats = Math.max(1, Number(fd.get('seats')) || (tier === 'lab' ? 25 : 1));
    const days = Math.max(0, Number(fd.get('days')) || 365);
    const count = Math.min(100, Math.max(1, Number(fd.get('count')) || 1));

    busy = true;
    notice = null;
    render();
    try {
      const result = await ports.mint({
        tier,
        owner_prefix: ownerPrefix,
        display_name: displayName || undefined,
        billing_email: billingEmail || undefined,
        seats,
        days: days > 0 ? days : undefined,
        grace_days: 7,
        order_ref: orderRef || undefined,
        note: note || undefined,
        count,
      });
      lastMinted = result.minted;
      overview = await ports.overview();
      notice = {
        tone: 'ok',
        text: `成功签发 ${result.minted.length} 份离线 Ed25519 授权码（${tier.toUpperCase()}），可直接复制发送客户或导出 CSV。`,
      };
    } catch (error: unknown) {
      notice = {
        tone: 'error',
        text: error instanceof ApiError ? error.message : error instanceof Error ? error.message : '签发失败',
      };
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
      notice = {
        tone: 'ok',
        text: currentlyRevoked ? `已恢复授权 ${licenseId}` : `已吊销授权 ${licenseId}，客户将立即回退至社区版。`,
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
      ['预估年化收入 ARR', `¥${data.stats.estimated_arr_cny.toLocaleString()}`, `≈ $${data.stats.estimated_arr_usd.toLocaleString()} USD`],
      ['有效 Pro 席位', String(data.stats.active_pro), '个人早鸟 / 专业版'],
      ['有效课题组 Lab', String(data.stats.active_lab), '高校与团队私有版'],
      ['累计签发 / 已吊销', `${data.stats.total_issued} / ${data.stats.revoked_count}`, '本地 Rust 不可篡改账本'],
    ];
    for (const [label, val, sub] of kpis) {
      const box = el('div', 'sc-kpi');
      box.append(el('span', 'sc-kpi-label', label), el('strong', 'sc-kpi-value', val), el('small', 'sc-kpi-sub', sub));
      kpiRow.append(box);
    }
    parent.append(kpiRow);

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
          ? `当前签发密钥 ID：${data.issuer.key_id} · 已自动加入信任列表（${data.trusted_public_keys.length} 把受信公钥）`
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
        void copyText(envLine).then(() => setNotice('ok', '已复制 TOFU_LICENSE_PUBLIC_KEYS 环境变量配置。'));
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

    // 3. 1-Click Mint Desk
    const mintCard = el('section', 'sc-card');
    mintCard.append(
      el('h3', 'sc-card-title', '零代码一键发码工坊'),
      el('p', 'sc-card-desc', '先点一个常用套餐卡片，再填客户信息或批量数量（支持一次生成 1~100 个码导出 CSV 上传爱发电/发卡网）。'),
    );

    const presetRow = el('div', 'sc-preset-grid');
    for (const preset of MINT_PRESETS) {
      const btn = el('button', 'sc-preset-btn');
      btn.type = 'button';
      btn.dataset.presetId = preset.id;
      btn.dataset.active = String(activePreset.id === preset.id);
      btn.append(el('strong', '', preset.label), el('span', '', preset.badge));
      btn.addEventListener('click', () => {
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
        void copyText(lastMinted.map(m => m.token).join('\n')).then(() => setNotice('ok', '已复制授权码到剪贴板！'));
      });
      const copyZh = el('button', 'btn btn-secondary btn-sm', '复制中文微信发货话术');
      copyZh.type = 'button';
      copyZh.addEventListener('click', () => {
        void copyText(buildCustomerDeliveryMessage(first, 'zh')).then(() => setNotice('ok', '已复制中文发货话术，直接粘贴到微信即可发送！'));
      });
      const copyEn = el('button', 'btn btn-secondary btn-sm', '复制英文邮件话术');
      copyEn.type = 'button';
      copyEn.addEventListener('click', () => {
        void copyText(buildCustomerDeliveryMessage(first, 'en')).then(() => setNotice('ok', '已复制英文发货邮件模板！'));
      });
      const csvBtn = el('button', 'btn btn-secondary btn-sm', '导出 CSV 码池');
      csvBtn.type = 'button';
      csvBtn.addEventListener('click', () => downloadCsv(lastMinted, `tofu-licenses-${Date.now()}.csv`));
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
    search.addEventListener('input', () => {
      searchQuery = search.value.trim().toLowerCase();
      render();
    });
    const exportAllBtn = el('button', 'btn btn-secondary btn-sm', '导出全部 CSV');
    exportAllBtn.type = 'button';
    exportAllBtn.disabled = data.issued.length === 0;
    exportAllBtn.addEventListener('click', () => downloadCsv(data.issued, 'tofu-all-issued-licenses.csv'));
    ledgerTools.append(search, exportAllBtn);
    ledgerHead.append(ledgerTools);
    ledgerCard.append(ledgerHead);

    const filtered = data.issued.filter(item => {
      if (!searchQuery) return true;
      return [item.license_id, item.display_name, item.billing_email, item.order_ref, item.note, item.tier]
        .filter(Boolean)
        .some(v => String(v).toLowerCase().includes(searchQuery));
    });

    if (!filtered.length) {
      ledgerCard.append(el('p', 'sc-card-desc', '暂无匹配记录 — 在上方点一次「立即签发离线授权码」即可看到第一笔客户证书。'));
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
        td2.textContent = [item.display_name || item.owner_user_id, item.billing_email, item.order_ref].filter(Boolean).join(' · ');
        const td3 = doc.createElement('td');
        td3.textContent = `${item.seats} 席 · 至 ${fmtDate(item.expires_at)}`;
        const td4 = doc.createElement('td');
        const badge = el('span', item.revoked ? 'sc-badge sc-badge--revoked' : 'sc-badge sc-badge--ok', item.revoked ? '已吊销' : '生效中');
        td4.append(badge);
        const td5 = doc.createElement('td');
        const rowBtns = el('div', 'sc-btn-row');
        const cpBtn = el('button', 'btn btn-secondary btn-sm', '复制码');
        cpBtn.type = 'button';
        cpBtn.addEventListener('click', () => {
          void copyText(item.token).then(() => setNotice('ok', `已复制 ${item.license_id} 的授权码。`));
        });
        const msgBtn = el('button', 'btn btn-secondary btn-sm', '发货话术');
        msgBtn.type = 'button';
        msgBtn.addEventListener('click', () => {
          void copyText(buildCustomerDeliveryMessage(item, 'zh')).then(() => setNotice('ok', '已复制中文发货话术！'));
        });
        const revBtn = el('button', 'btn btn-secondary btn-sm', item.revoked ? '恢复' : '吊销');
        revBtn.type = 'button';
        revBtn.disabled = busy;
        revBtn.dataset.studioRevokeId = item.license_id;
        revBtn.addEventListener('click', () => { void handleToggleRevoke(item.license_id, item.revoked); });
        rowBtns.append(cpBtn, msgBtn, revBtn);
        td5.append(rowBtns);
        tr.append(td1, td2, td3, td4, td5);
        tbody.append(tr);
      }
      table.append(thead, tbody);
      ledgerCard.append(table);
    }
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
      void copyText(envContent).then(() => setNotice('ok', '已复制 deploy/.env 配置！'));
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
