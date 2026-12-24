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
  license_private_issuer_required: '此处不能签发或查看订单。请在独立的可信设备设置 TOFU_AUTH_MODE=private，仅监听本机地址。重启签发服务，用管理员凭据登录后再打开此页。不要将密钥复制到共享实例。',
  license_issuer_disabled: '这是验签端，签发和台账均已锁定。请在独立的私有签发机操作。切勿移除客户发行版的验签公钥。',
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
  if (value === 'unrestricted') return '此安装包未固定公钥。请使用签发机的编译时配置重新构建。';
  if (value === 'invalid') return '验签配置无效，请重新复制完整的编译时公钥配置并构建。';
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
  const reload = createButton({ label: '重新检查', size: 'sm', disabled: busy, onClick: refresh },doc);
  reload.classList.add('btn','btn-secondary','btn-sm');
  reload.dataset.recheckIssuer = 'true';
  head.append(title,reload);
  box.append(head);
  function line(label: string, ok: boolean, detail: string) {
    const row = doc.createElement('div');
    row.className = 'sc-btn-row';
    const badge = doc.createElement('span');
    badge.className = 'sc-badge ' + (ok ? 'sc-badge--ok' : 'sc-badge--revoked');
    badge.textContent = label + (ok ? ' · 通过' : ' · 待处理');
    const hint = doc.createElement('span');
    hint.className = 'sc-card-desc';
    hint.textContent = detail;
    row.append(badge, hint);
    box.append(row);
  }
  const authorized = check?.auth_mode === 'private';
  line('签发环境', authorized, authorized ? '私有登录已验证。请另行确认网络隔离和设备访问权限。'
    : '未收到私有环境检查结果。请更新签发服务并重新登录。');
  const ready = canSign(data);
  line('签发密钥', ready, ready ? '密钥对与本机验签公钥一致。客户安装包请在“部署”中单独核对。'
    : check?.issuer === 'missing' ? '请在“发码”中初始化密钥，再加密备份 licensing 目录。'
    : check?.issuer === 'untrusted' ? '检查 public_keys.json。缺失当前公钥时可重新登记，保留历史公钥。'
    : '请从可信备份恢复匹配的 issuer_key.json 和 public_keys.json，切勿直接轮换。');
  const settings = check?.merchant_configured && check.sku_configured && data.afdian_configured;
  const fixes = [];
  if (!check?.merchant_configured) fixes.push('填写 afdian.user_id 和 token');
  if (!check?.sku_configured) fixes.push('用真实订单的 sku_detail[0].sku_id 填写 early_bird_sku，勿填商品链接');
  line('爱发电配置', Boolean(settings), settings ? '本机字段已填写。尚未联网核实商品、凭据或付款。'
    : '请在私有 config/payments.json 中' + (fixes.join('，') || '核对爱发电配置') + '。仍可人工核款。');
  if (deploy && ready && check?.expected_verification) {
    const expected = check.expected_verification;
    const probe = createField({ label: '客户安装包公钥核对', value: '' },doc);
    const input = probe.control as HTMLInputElement;
    input.name = 'distribution_verification';
    input.classList.add('settings-input');
    input.autocomplete = 'off';
    input.spellcheck = false;
    const how = doc.createElement('p');
    how.className = 'sc-card-desc';
    how.textContent = '在待交付的测试安装中登录，打开 /api/v4/licensing/status，仅复制 data.verification 的值到下方。无需授权码、私钥或完整响应。核对只在本页进行。';
    const result = doc.createElement('p');
    result.setAttribute('role','status');
    result.dataset.verificationResult = 'true';
    const update = () => { result.textContent = compare(input.value.trim(),expected); };
    input.addEventListener('input',update);
    update();
    box.append(how,probe.el,result);
  }
  parent.append(box);
}
