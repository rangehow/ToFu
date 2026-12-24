import { createButton, createField } from '../ui';
import type { AdminOverview } from './studio-console';

export interface IssuerPreflight {
  auth_mode: 'private';
  issuer: 'missing' | 'invalid' | 'untrusted' | 'ready';
  expected_verification: string | null;
  merchant_configured: boolean;
  sku_configured: boolean;
}

export const accessHelp: Record<string, string> = {
  license_private_issuer_required: '当前处于开放模式或未以管理员登录，暂时不能签发或查看订单。点下方按钮即可开启私有登录保护（无需命令行；若受环境变量控制，则需设置 TOFU_AUTH_MODE=private 后重启），用管理员凭据登录后自动进入签发台。',
  license_issuer_disabled: '这是客户验签版，签发和台账均已锁定。请在你自己的本机管理台操作，切勿移除客户发行版的验签公钥。',
  issuer_key_mismatch: '签发身份与验签公钥不一致。请检查 licensing 备份和 public_keys.json，修复后重新检查。',
};

export function canSign(data: AdminOverview): boolean {
  const check = data.preflight;
  return check?.auth_mode === 'private' && check.issuer === 'ready'
    && /^embedded\/[0-9a-f]{64}$/.test(check.expected_verification ?? '')
    && Boolean(data.issuer && data.trusted_public_keys.includes(data.issuer.public_key_b64));
}

export function canLookup(data: AdminOverview): boolean {
  return canSign(data) && data.afdian_configured === true
    && data.preflight?.merchant_configured === true && data.preflight.sku_configured === true;
}

function compare(value: string, expected: string): string {
  if (!value) return '尚未核对客户安装包。';
  if (value === 'unrestricted') return '此安装包未固定公钥。请先将公钥填入 GitHub 变量并重新打包。';
  if (value === 'invalid') return '验签配置无效，请重新复制公钥值并重新打包。';
  if (!/^(embedded|runtime)\/[0-9a-f]{64}$/.test(value)) return '格式不正确。请只复制 verification 字段的值。';
  if (value.startsWith('runtime/')) return '仅使用运行时配置。请将 TOFU_DISTRIBUTION_PUBLIC_KEYS 固定在客户发行版中再构建。';
  if (value !== expected) return '公钥集合不匹配。请核对当前及历史公钥，排除多余密钥后重新构建。';
  return '编译时公钥集合完全匹配。交付前仍需在该安装包上做激活验收。';
}

export function addPreflight(parent: HTMLElement, data: AdminOverview, deploy: boolean,
  refresh: () => void, busy: boolean): void {
  const doc = parent.ownerDocument;
  const check = data.preflight;
  const box = doc.createElement('section');
  box.className = 'sc-card sc-card--brass';
  const head = doc.createElement('div');
  head.className = 'sc-card-head';
  const title = doc.createElement('h3');
  title.className = 'sc-card-title';
  title.textContent = '开售检查';
  const reload = createButton({ label: '重新检查', size: 'sm', disabled: busy, onClick: refresh }, doc);
  reload.classList.add('btn', 'btn-secondary', 'btn-sm');
  reload.dataset.recheckIssuer = 'true';
  head.append(title, reload);
  box.append(head);

  function line(label: string, tone: 'ok' | 'muted' | 'revoked', statusText: string, detail: string) {
    const row = doc.createElement('div');
    row.className = 'sc-btn-row';
    const badge = doc.createElement('span');
    badge.className = `sc-badge sc-badge--${tone}`;
    badge.textContent = `${label} · ${statusText}`;
    const hint = doc.createElement('span');
    hint.className = 'sc-card-desc';
    hint.textContent = detail;
    row.append(badge, hint);
    box.append(row);
  }

  const authorized = check?.auth_mode === 'private';
  line(
    '签发环境',
    authorized ? 'ok' : 'revoked',
    authorized ? '通过' : '待处理',
    authorized
      ? '私有登录已验证。请确认仅本人可访问本机管理台。'
      : '未收到私有环境检查结果。请开启私有模式并重新登录。',
  );
  const ready = canSign(data);
  line(
    '签发密钥',
    ready ? 'ok' : 'revoked',
    ready ? '通过' : '待处理',
    ready
      ? '本机密钥已就绪，可直接发码。公开发版前请到「部署」把公钥粘进 GitHub 变量。'
      : check?.issuer === 'missing'
        ? '请点下方「一键初始化 Ed25519 签名密钥」，完成后备份数据目录中的 licensing 文件夹。'
        : check?.issuer === 'untrusted'
          ? '检查 public_keys.json。缺失当前公钥时可点「重新登记当前公钥」，保留历史公钥。'
          : '请从可信备份恢复匹配的 issuer_key.json 和 public_keys.json，切勿直接轮换。',
  );
  const afdianReady = Boolean(check?.merchant_configured && check.sku_configured && data.afdian_configured);
  const fixes = [];
  if (!check?.merchant_configured) fixes.push('填写 afdian.user_id 和 token');
  if (!check?.sku_configured) fixes.push('用真实订单的 sku_detail[0].sku_id 填写 early_bird_sku，勿填商品链接');
  line(
    '爱发电查单（可选）',
    afdianReady ? 'ok' : 'muted',
    afdianReady ? '已配置' : '未启用',
    afdianReady
      ? '本机字段已填写。尚未联网核实商品、凭据或付款。'
      : '使用微信/支付宝/Creem/Lemon Squeezy/Paddle 收款无需配置此项。如需历史爱发电查单，可在私有 config/payments.json 中'
        + (fixes.join('，') || '核对爱发电配置') + '。',
  );
  if (deploy && ready && check?.expected_verification) {
    const expected = check.expected_verification;
    const probe = createField({ label: '客户安装包公钥核对（可选验收）', value: '' }, doc);
    const input = probe.control as HTMLInputElement;
    input.name = 'distribution_verification';
    input.classList.add('settings-input');
    input.autocomplete = 'off';
    input.spellcheck = false;
    const how = doc.createElement('p');
    how.className = 'sc-card-desc';
    how.textContent = '在待交付的测试安装中登录，打开 /api/v4/licensing/status，仅复制 data.verification 的值到下方即可离线比对。无需授权码或私钥。';
    const result = doc.createElement('p');
    result.setAttribute('role', 'status');
    result.dataset.verificationResult = 'true';
    const update = () => { result.textContent = compare(input.value.trim(), expected); };
    input.addEventListener('input', update);
    update();
    box.append(how, probe.el, result);
  }
  parent.append(box);
}
