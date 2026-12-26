/**
 * Mint Workbench and Issuer Overview composition views for the ToFu Studio Admin Console.
 * Persists live FormData draft across notice/status re-renders so unsaved input is never wiped.
 */
import { canLookup, canSign } from '../preflight';
import { parseSmartOrderText } from '../analytics';
import { createButton, createDisclosureSummary, createField } from '../../ui';
import { copyTextToClipboard as copyText } from '../../core/clipboard';
import {
  buildCsvExport,
  buildCustomerDeliveryMessage,
  fmtDate,
  fmtDateDay,
  makeOrderRef,
  MINT_PRESETS,
  proOffer,
  QUICK_ORDERS,
  type AdminOverview,
  type StudioConsoleContext,
} from './types';
import {
  renderChartsPanel,
  renderExecutiveKpis,
  renderKeyVaultCard,
  renderSmartRadar,
} from './overview-views';
import { renderLedger } from './management-views';

export function renderMintStudio(ctx: StudioConsoleContext, parent: HTMLElement, data: AdminOverview): void {
  const { doc, state, el } = ctx;
  if (state.renewal) {
    const banner = el('section', 'sc-card sc-card--brass');
    const head = el('div', 'sc-card-head');
    const copy = el('div');
    copy.append(
      el('h3', 'sc-card-title', '续期模式 · ' + (state.renewal.display_name || state.renewal.owner_user_id)),
      el('p', 'sc-card-desc', `原证书 ${state.renewal.license_id} · 原到期 ${fmtDate(state.renewal.expires_at)}。请先核实新订单是同一买家。续期从原到期时间和现在中较晚者起算，需交付新码。`),
    );
    const cancel = el('button', 'btn btn-secondary btn-sm', '取消续期');
    cancel.type = 'button';
    cancel.disabled = state.busy;
    cancel.onclick = () => { state.renewal = null; state.draft = null; state.orderNumber = ''; ctx.render(); };
    head.append(copy, cancel);
    banner.append(head);
    parent.append(banner);
  }

  const mintCard = el('section', 'sc-card');
  mintCard.id = 'studioMintWorkbench';
  const mintHead = el('div', 'sc-card-head');
  const mintCopy = el('div');
  mintCopy.append(
    el('h3', 'sc-card-title', state.renewal ? '人工核款并顺延续期' : '智能签发工作台 · 3 秒极速发码'),
    el('p', 'sc-card-desc', '支持粘贴微信/支付宝/海外邮件收款原文自动解析，或点快捷按钮一键填单；右侧实时预览授权卡并防重单。'),
  );
  mintHead.append(mintCopy);
  mintCard.append(mintHead);

  const split = el('div', 'sc-mint-split');
  const leftCol = el('div', 'sc-mint-form');
  const rightCol = el('div', 'sc-pass-stack');

  if (!state.renewal) {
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
    if (state.smartPasteFeedback) {
      pasteBox.append(el('p', 'sc-card-desc', state.smartPasteFeedback));
    }
    leftCol.append(pasteBox);

    const applySmartPaste = () => {
      const parsed = parseSmartOrderText(pasteInput.value);
      state.smartPasteFeedback = parsed.summary;
      if (parsed.matchedFields.length === 0) {
        ctx.render();
        return;
      }
      const targetPreset = parsed.values.presetId
        ? (MINT_PRESETS.find(p => p.id === parsed.values.presetId) ?? state.activePreset)
        : state.activePreset;
      state.activePreset = targetPreset;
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
      state.draft = nextDraft;
      ctx.render();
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
    void ctx.handleMintSubmit(form);
  });

  if (!state.renewal) {
    const quickBar = el('div', 'sc-quick-fill');
    quickBar.append(el('span', 'sc-quick-label', '1 键常用订单：'));
    for (const q of QUICK_ORDERS) {
      const qBtn = el('button', 'btn btn-secondary btn-sm', q.label);
      qBtn.type = 'button';
      qBtn.dataset.quickOrder = q.id;
      qBtn.addEventListener('click', () => {
        const targetPreset = MINT_PRESETS.find(p => p.id === q.presetId) ?? MINT_PRESETS[0];
        state.activePreset = targetPreset;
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
        state.draft = nextDraft;
        state.smartPasteFeedback = '';
        ctx.render();
      });
      quickBar.append(qBtn);
    }
    leftCol.append(quickBar);

    const presetRow = el('div', 'sc-preset-grid');
    for (const preset of MINT_PRESETS) {
      const btn = el('button', 'sc-preset-btn');
      btn.type = 'button';
      btn.dataset.presetId = preset.id;
      btn.dataset.active = String(state.activePreset.id === preset.id);
      btn.append(el('strong', '', preset.label), el('span', '', preset.badge));
      btn.addEventListener('click', () => {
        state.draft = null;
        state.activePreset = preset;
        ctx.render();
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
    opt.selected = state.activePreset.tier === val;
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

  const primaryGrid = el('div', 'sc-form-grid');
  primaryGrid.append(
    addField('display_name', '客户称呼 / 课题组名', '', 'text', '如：张同学 / 清华 NLP 组'),
    addField('billing_email', '客户邮箱（选填）', '', 'email', 'buyer@university.edu'),
    addField('order_ref', '订单号（防重复 & 对账）', '', 'text', '点上方快捷按钮自动生成，或贴平台单号'),
    tierWrap,
    currency.el,
    addField('amount', '实收金额', '', 'text', '如 199.00'),
  );
  const noteInput = addField('note', '内部备注', state.activePreset.note, 'text', '如：微信直连第 1 单');
  noteInput.classList.add('sc-field--wide');
  primaryGrid.append(noteInput);

  const advFold = el('details', 'sc-fold');
  advFold.append(createDisclosureSummary(doc, '高级参数（席位数 · 有效天数 · 宽限期 · 批量发码 · 渠道成本）'));
  const advGrid = el('div', 'sc-form-grid');
  advGrid.append(
    addField('seats', '席位数', String(state.activePreset.seats), 'number'),
    addField('days', '有效天数（付费至少 1 天）', String(state.activePreset.days), 'number'),
    addField('grace_days', '到期后离线宽限天数', '0', 'number'),
    addField('count', '批量数量（1~100）', '1', 'number'),
    addField('owner_prefix', '标识前缀', state.activePreset.ownerPrefix, 'text'),
    addField('cost', '直接成本 / 手续费（选填）', '', 'text', '如 3.50'),
  );
  advFold.append(advGrid);

  const submitRow = el('div', 'sc-btn-row');
  const submitBtn = el('button', 'btn btn-primary', data.issuer ? (state.renewal ? '人工核款并续期' : '立即签发离线授权码') : '请先初始化签名密钥');
  submitBtn.type = 'submit';
  submitBtn.disabled = state.busy || !canSign(data);
  submitBtn.dataset.studioMintSubmit = 'true';
  submitRow.append(submitBtn);

  form.append(primaryGrid, advFold, submitRow);

  if (state.draft) {
    for (const [name, value] of state.draft) {
      const field = form.elements.namedItem(name);
      if (field instanceof HTMLInputElement || field instanceof HTMLSelectElement) field.value = String(value);
    }
  }
  if (state.renewal) {
    for (const [key, value] of Object.entries({
      tier: state.renewal.tier,
      seats: state.renewal.seats,
      count: 1,
      owner_prefix: state.renewal.owner_user_id,
      display_name: state.renewal.display_name ?? '',
      billing_email: state.renewal.billing_email ?? '',
    })) {
      const control = form.elements.namedItem(key) as HTMLInputElement | HTMLSelectElement;
      control.value = String(value);
      control.disabled = true;
    }
    (form.elements.namedItem('days') as HTMLInputElement).min = '1';
  }
  leftCol.append(form);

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

  const updatePassPreview = (persistDraft: boolean) => {
    const fd = new FormData(form);
    if (persistDraft) {
      state.draft = fd;
    }
    const tVal = String(fd.get('tier') || state.activePreset.tier);
    const tierLabel = tVal === 'lab' ? 'RESEARCH LAB' : tVal === 'enterprise' ? 'ENTERPRISE' : 'STUDIO PRO';
    passTierBadge.textContent = tierLabel;
    const dName = String(fd.get('display_name') || '').trim();
    const bEmail = String(fd.get('billing_email') || '').trim();
    const seatsN = Number(fd.get('seats') || state.activePreset.seats || 1);
    const countN = Number(fd.get('count') || 1);
    const daysN = Number(fd.get('days') || state.activePreset.days || 0);
    const cur = String(fd.get('currency') || '');
    const amt = String(fd.get('amount') || '').trim();
    const cst = String(fd.get('cost') || '').trim();
    const ref = String(fd.get('order_ref') || '').trim();

    passCustomer.textContent = dName || (state.renewal ? (state.renewal.display_name || state.renewal.owner_user_id) : '待填写客户称呼');
    passEmail.textContent = bEmail ? `${bEmail} · 本地离线验签` : '未填邮箱 · 本地离线验签，断网可用';
    kvSeats.strong.textContent = countN > 1 ? `${seatsN} 席 × ${countN} 份` : `${seatsN} 席位`;

    const nowSec = data.as_of ?? Math.floor(Date.now() / 1000);
    const baseSec = state.renewal?.expires_at && state.renewal.expires_at > nowSec ? state.renewal.expires_at : nowSec;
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

  form.addEventListener('input', () => updatePassPreview(true));
  form.addEventListener('change', () => updatePassPreview(true));
  updatePassPreview(false);
  rightCol.append(passCard);

  if (state.lastMinted.length > 0) {
    const resultBox = el('div', 'sc-mint-result');
    const head = el('div', 'sc-card-head');
    head.append(el('strong', '', `🎉 刚签发 ${state.lastMinted.length} 份授权码（即刻发货）`));
    const first = state.lastMinted[0];
    const actions = el('div', 'sc-btn-row');
    const copyZh = el('button', 'btn btn-emerald btn-sm', '复制中文微信发货话术');
    copyZh.type = 'button';
    copyZh.addEventListener('click', () => {
      void copyText(buildCustomerDeliveryMessage(first, 'zh')).then(ctx.copied);
    });
    const copyEn = el('button', 'btn btn-secondary btn-sm', '复制英文邮件话术');
    copyEn.type = 'button';
    copyEn.addEventListener('click', () => {
      void copyText(buildCustomerDeliveryMessage(first, 'en')).then(ctx.copied);
    });
    const copyTok = el('button', 'btn btn-secondary btn-sm', '仅复制授权码');
    copyTok.type = 'button';
    copyTok.addEventListener('click', () => {
      void copyText(state.lastMinted.map(m => m.token).join('\n')).then(ctx.copied);
    });
    const csvBtn = el('button', 'btn btn-secondary btn-sm', '导出 CSV');
    csvBtn.type = 'button';
    csvBtn.addEventListener('click', () => ctx.downloadCsv(buildCsvExport(state.lastMinted), `tofu-licenses-${Date.now()}.csv`));
    actions.append(copyZh, copyEn, copyTok, csvBtn);

    if (first.payment && first.order_ref && !first.delivered_at) {
      const markDone = el('button', 'btn btn-primary btn-sm', '标记已交付');
      markDone.type = 'button';
      markDone.addEventListener('click', () => {
        state.confirmation = { record: first, action: 'delivered' };
        state.activeSubTab = 'orders';
        ctx.render();
      });
      actions.append(markDone);
    }

    const preview = el('textarea', 'sc-token-preview');
    preview.readOnly = true;
    preview.rows = Math.min(5, Math.max(2, state.lastMinted.length));
    preview.value = state.lastMinted.map(m => m.token).join('\n');
    resultBox.append(head, preview, actions);
    rightCol.append(resultBox);
  }

  split.append(leftCol, rightCol);
  mintCard.append(split);
  parent.append(mintCard);
}

export function renderIssuerView(ctx: StudioConsoleContext, parent: HTMLElement): void {
  const { doc, state, el } = ctx;
  const data = state.overview;
  if (!data) return;

  renderExecutiveKpis(ctx, parent, data);
  if (!canSign(data)) {
    parent.append(renderKeyVaultCard(ctx, data));
  }
  renderSmartRadar(ctx, parent, data);
  renderChartsPanel(ctx, parent, data);
  renderMintStudio(ctx, parent, data);
  if (canSign(data)) {
    parent.append(renderKeyVaultCard(ctx, data));
  }

  if (!state.renewal || (state.renewal.tier === 'pro' && state.renewal.seats === 1 && !state.renewal.tenant_id)) {
    const afdianFold = el('details', 'sc-fold');
    if (data.afdian_configured) afdianFold.open = true;
    afdianFold.append(createDisclosureSummary(doc, '其他渠道 · 爱发电历史订单查单（可选，不用爱发电可忽略）'));
    const verify = el('form', '');
    const order = createField({ label: '爱发电订单号', value: state.orderNumber, required: true }, doc);
    const number = order.control as HTMLInputElement;
    number.name = 'afdian_order';
    number.inputMode = 'numeric';
    number.pattern = '[0-9]+';
    number.required = true;
    number.classList.add('settings-input');
    const check = createButton({
      label: state.busy ? '处理中…' : state.renewal ? '查单并续期 365 天' : '查单并签发 Pro 年卡',
      type: 'submit',
      variant: 'primary',
      disabled: state.busy || !canLookup(data),
    }, doc);
    check.classList.add('btn', 'btn-primary');
    check.dataset.verifyAfdian = 'true';
    const controls = el('div', 'sc-btn-row');
    controls.append(order.el, check);
    verify.append(
      el('p', 'sc-card-desc', `仅限历史已配置的 ¥${proOffer.earlyBirdCny} 早鸟年卡商品。核对成功后签发 1 份 365 天授权，请在原订单渠道回复买家。`),
      controls,
    );
    verify.addEventListener('submit', event => {
      event.preventDefault();
      state.orderNumber = number.value.trim();
      void ctx.issue({ afdian_order: state.orderNumber, ...(state.renewal && { renew_license_id: state.renewal.license_id }) });
    });
    if (data.afdian_configured === false) {
      check.disabled = true;
      verify.append(el('p', 'sc-card-desc', '当前未启用爱发电查单，不影响上方微信/支付宝/海外 MoR 正常发码。'));
    }
    afdianFold.append(verify);
    parent.append(afdianFold);
  }

  renderLedger(ctx, parent, data);
}
