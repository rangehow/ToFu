import { createButton, createField } from '../ui';
import { createDisclosureSummary } from '../ui/disclosure';
import type { AdminOverview } from './studio-console';

export interface IssuerPreflight {
  auth_mode: 'open' | 'private';
  issuer: 'missing' | 'invalid' | 'untrusted' | 'ready';
  expected_verification: string | null;
  merchant_configured: boolean;
  sku_configured: boolean;
}

export function isAuthorizedIssuerMode(authMode: string | undefined): boolean {
  return authMode === 'private' || authMode === 'open';
}

export const accessHelp: Record<string, string> = {
  license_private_issuer_required: '当前部署模式或会话不允许签发（多用户模式不支持签发；私有模式需使用管理员凭据登录；若受环境变量控制，请在个人本机使用 open 或 TOFU_AUTH_MODE=private 后重新进入）。',
  license_issuer_disabled: '这是客户验签版，签发和台账均已锁定。请在你自己的本机管理台操作，切勿移除客户发行版的验签公钥。',
  issuer_key_mismatch: '签发身份与验签公钥不一致。请检查 licensing 备份和 public_keys.json，修复后重新检查。',
};

export function canSign(data: AdminOverview): boolean {
  const check = data.preflight;
  return isAuthorizedIssuerMode(check?.auth_mode) && check?.issuer === 'ready'
    && /^embedded\/[0-9a-f]{64}$/.test(check.expected_verification ?? '')
    && Boolean(data.issuer && data.trusted_public_keys.includes(data.issuer.public_key_b64));
}

export function canLookup(data: AdminOverview): boolean {
  return canSign(data) && data.afdian_configured === true
    && data.preflight?.merchant_configured === true && data.preflight.sku_configured === true;
}

function compare(value: string, expected: string): { tone: 'ok' | 'warn' | 'revoked' | 'muted'; text: string } {
  if (!value) return { tone: 'muted', text: '尚未核对客户安装包。' };
  if (value === 'unrestricted') return { tone: 'revoked', text: '此安装包未固定公钥。请先将公钥填入 GitHub 变量并重新打包。' };
  if (value === 'invalid') return { tone: 'revoked', text: '验签配置无效，请重新复制公钥值并重新打包。' };
  if (!/^(embedded|runtime)\/[0-9a-f]{64}$/.test(value)) return { tone: 'warn', text: '格式不正确。请只复制 verification 字段的值。' };
  if (value.startsWith('runtime/')) return { tone: 'warn', text: '仅使用运行时配置。请将 TOFU_DISTRIBUTION_PUBLIC_KEYS 固定在客户发行版中再构建。' };
  if (value !== expected) return { tone: 'revoked', text: '公钥集合不匹配。请核对当前及历史公钥，排除多余密钥后重新构建。' };
  return { tone: 'ok', text: '编译时公钥集合完全匹配。交付前仍需在该安装包上做激活验收。' };
}

export function addPreflight(
  parent: HTMLElement,
  data: AdminOverview,
  deploy: boolean,
  refresh: () => void,
  busy: boolean,
): void {
  const doc = parent.ownerDocument;
  const check = data.preflight;
  const authorized = isAuthorizedIssuerMode(check?.auth_mode);
  const isPrivate = check?.auth_mode === 'private';
  const ready = canSign(data);
  const afdianReady = Boolean(check?.merchant_configured && check.sku_configured && data.afdian_configured);
  const hasBlocker = !authorized || !ready;

  // Compact executive health bar when healthy; auto-expands on any blocker or in Deploy tab.
  const bar = doc.createElement('details');
  bar.className = hasBlocker ? 'sc-health-bar sc-health-bar--alert' : 'sc-health-bar';
  if (hasBlocker || deploy) bar.open = true;

  const summary = createDisclosureSummary(doc);
  summary.classList.add('sc-health-summary');

  const chips = doc.createElement('div');
  chips.className = 'sc-health-chips';

  const chip = (label: string, tone: 'ok' | 'muted' | 'revoked') => {
    const badge = doc.createElement('span');
    badge.className = `sc-badge sc-badge--${tone}`;
    badge.textContent = label;
    return badge;
  };

  const titleLabel = doc.createElement('strong');
  titleLabel.style.fontSize = '12.5px';
  titleLabel.style.color = 'var(--sc-heading)';
  titleLabel.textContent = hasBlocker ? '开售检查 · 待处理' : '系统健康 · 签发就绪';

  chips.append(
    titleLabel,
    chip(
      authorized
        ? (isPrivate ? '私有保护 · 正常' : '本地开放 · 正常')
        : '签发环境 · 未就绪',
      authorized ? 'ok' : 'revoked',
    ),
    chip(`Ed25519 密钥 · ${ready ? data.issuer?.key_id ?? '就绪' : '待初始化'}`, ready ? 'ok' : 'revoked'),
  );
  if (afdianReady) {
    chips.append(chip('爱发电查单 · 已启用', 'ok'));
  }

  const rightControls = doc.createElement('div');
  rightControls.className = 'sc-btn-row';
  const expandHint = doc.createElement('span');
  expandHint.className = 'sc-card-desc';
  expandHint.style.margin = '0';
  expandHint.textContent = hasBlocker || deploy ? '查看核验项' : '展开详情';
  const reload = createButton({ label: '重新检查', size: 'sm', disabled: busy, onClick: refresh }, doc);
  reload.classList.add('btn', 'btn-secondary', 'btn-sm');
  reload.dataset.recheckIssuer = 'true';
  reload.addEventListener('click', e => {
    e.stopPropagation();
  });
  rightControls.append(expandHint, reload);
  summary.append(chips, rightControls);
  bar.append(summary);

  const body = doc.createElement('div');
  body.className = 'sc-health-body';

  function line(label: string, tone: 'ok' | 'muted' | 'revoked', statusText: string, detail: string) {
    const row = doc.createElement('div');
    row.className = 'sc-btn-row';
    const badge = doc.createElement('span');
    badge.className = `sc-badge sc-badge--${tone}`;
    badge.textContent = `${label} · ${statusText}`;
    const hint = doc.createElement('span');
    hint.className = 'sc-card-desc';
    hint.style.margin = '0';
    hint.textContent = detail;
    row.append(badge, hint);
    body.append(row);
  }

  line(
    '签发环境',
    authorized ? 'ok' : 'revoked',
    authorized ? (isPrivate ? '私有模式通过' : '本地开放模式通过') : '待处理',
    authorized
      ? (isPrivate
          ? '私有登录已验证。请确认仅本人可访问本机管理台。'
          : '个人本机开放模式已就绪，可直接签发（仅本机回环访问有效，无需切换私有登录）。')
      : '未收到受支持的签发环境检查结果。请在个人 open 或 private 模式本机访问。',
  );
  line(
    '签发密钥',
    ready ? 'ok' : 'revoked',
    ready ? '通过' : '待处理',
    ready
      ? '本机密钥已就绪，可直接发码。公开发版前请到「发布与安全」把公钥粘进 GitHub 变量。'
      : check?.issuer === 'missing'
        ? '请点下方「一键初始化 Ed25519 签名密钥」，完成后备份数据目录中的 licensing 文件夹。'
        : check?.issuer === 'untrusted'
          ? '检查 public_keys.json。缺失当前公钥时可点「重新登记当前公钥」，保留历史公钥。'
          : '请从可信备份恢复匹配的 issuer_key.json 和 public_keys.json，切勿直接轮换。',
  );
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
    const probeBox = doc.createElement('div');
    probeBox.style.marginTop = '6px';
    probeBox.style.paddingTop = '10px';
    probeBox.style.borderTop = '1px solid rgba(255,255,255,0.08)';
    probeBox.style.display = 'flex';
    probeBox.style.flexDirection = 'column';
    probeBox.style.gap = '8px';

    const probe = createField({ label: '客户安装包公钥核对（离线验收工具）', value: '' }, doc);
    const input = probe.control as HTMLInputElement;
    input.name = 'distribution_verification';
    input.classList.add('settings-input');
    input.placeholder = '粘贴客户安装包的 data.verification（格式 embedded/<sha256>）';
    input.autocomplete = 'off';
    input.spellcheck = false;
    const how = doc.createElement('p');
    how.className = 'sc-card-desc';
    how.textContent = '在待交付的测试安装中登录，打开 /api/v4/licensing/status，仅复制 data.verification 的值到下方即可离线比对。无需授权码或私钥。';
    const result = doc.createElement('p');
    result.setAttribute('role', 'status');
    result.dataset.verificationResult = 'true';
    const update = () => {
      const verdict = compare(input.value.trim(), expected);
      result.className = `sc-badge sc-badge--${verdict.tone}`;
      result.style.whiteSpace = 'normal';
      result.style.width = 'fit-content';
      result.textContent = verdict.text;
    };
    input.addEventListener('input', update);
    update();
    probeBox.append(how, probe.el, result);
    body.append(probeBox);
  }

  bar.append(body);
  parent.append(bar);
}
