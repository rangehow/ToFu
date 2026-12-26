/**
 * Ledger, Customer 360 CRM, Offline Token Inspector, and Release/Deploy views
 * for the ToFu Studio Admin Console.
 */
import { canSign } from '../preflight';
import { filters, subscriptionLedger, type Fulfillment, type LedgerRow, type OrderFilter } from '../subscriptions';
import {
  buildCustomerProfiles,
  decodeLicenseToken,
  formatMoney,
  inferChannel,
  type CustomerLifecycle,
  type CustomerProfile,
} from '../analytics';
import { createButton, createDisclosureSummary } from '../../ui';
import { copyTextToClipboard as copyText } from '../../core/clipboard';
import {
  buildCsvExport,
  buildCustomerDeliveryMessage,
  buildSalesCsv,
  fmtDate,
  fmtDateDay,
  GITHUB_DESKTOP_WORKFLOW_URL,
  GITHUB_RELEASES_NEW_URL,
  GITHUB_VARIABLES_URL,
  LAUNCH_STEPS,
  saveChecklist,
  type AdminOverview,
  type CustomerSegment,
  type IssuedLicenseRecord,
  type SortMode,
  type StudioConsoleContext,
} from './types';

export function renderLedger(ctx: StudioConsoleContext, parent: HTMLElement, data: AdminOverview): void {
  const { doc, state, el } = ctx;
  const ledger = subscriptionLedger(data);
  const ledgerCard = el('section', 'sc-card');
  const ledgerHead = el('div', 'sc-card-head');
  ledgerHead.append(el('h3', 'sc-card-title', `已签发订单台账 (${data.issued.length})`));

  const ledgerTools = el('div', 'sc-btn-row');
  const search = el('input', 'settings-input');
  search.type = 'search';
  search.placeholder = '搜订单号、客户、邮箱、证书…';
  search.value = state.searchQuery;

  const sortSel = el('select', 'settings-input');
  sortSel.setAttribute('aria-label', '排序方式');
  for (const [val, label] of [['newest', '最新签发'], ['expiring', '最快到期'], ['amount', '金额优先']] as const) {
    const opt = doc.createElement('option');
    opt.value = val;
    opt.textContent = label;
    opt.selected = state.sortMode === val;
    sortSel.append(opt);
  }
  sortSel.addEventListener('change', () => {
    state.sortMode = sortSel.value as SortMode;
    renderMatches();
  });

  const exportAllBtn = el('button', 'btn btn-secondary btn-sm', '导出全部授权码');
  exportAllBtn.type = 'button';
  exportAllBtn.disabled = data.issued.length === 0;
  exportAllBtn.addEventListener('click', () => ctx.downloadCsv(buildCsvExport(data.issued), 'tofu-all-issued-licenses.csv'));
  const sales = createButton({
    label: '导出核款 CSV',
    size: 'sm',
    disabled: !data.issued.some(record => record.payment),
    onClick: () => ctx.downloadCsv(buildSalesCsv(data.issued), 'tofu-receipts.csv'),
  }, doc);
  sales.classList.add('btn', 'btn-secondary', 'btn-sm');
  ledgerTools.append(search, sortSel, sales, exportAllBtn);
  ledgerHead.append(ledgerTools);
  ledgerCard.append(ledgerHead);

  const choices = el('div', 'sc-btn-row');
  for (const [key, label] of Object.entries(filters) as [OrderFilter, string][]) {
    const button = el('button', 'btn btn-sm ' + (state.filter === key ? 'btn-primary' : 'btn-secondary'),
      label + ' ' + ledger.counts[key]);
    button.type = 'button';
    button.dataset.orderFilter = key;
    button.setAttribute('aria-pressed', String(state.filter === key));
    button.onclick = () => { state.filter = key; state.confirmation = null; ctx.render(); };
    choices.append(button);
  }
  const reload = el('button', 'btn btn-secondary btn-sm', '刷新台账');
  reload.type = 'button';
  reload.disabled = state.busy;
  reload.onclick = () => { void ctx.recheck(); };
  choices.append(reload);
  ledgerCard.append(
    choices,
    el('p', 'sc-card-desc', '按签发机时间 ' + fmtDate(ledger.now) + ' 计算。点击任意行右侧「详情」可打开完整时间轴与多语种话术抽屉。'),
  );

  if (state.confirmation) {
    const { record, action } = state.confirmation;
    const panel = el('section', 'sc-card sc-card--brass');
    const confirm = el('button', 'btn btn-primary btn-sm', action === 'delivered' ? '确认已交付' : '确认已全额退款并吊销');
    confirm.type = 'button';
    confirm.dataset.confirmOrder = record.license_id;
    confirm.disabled = state.busy;
    confirm.onclick = () => { void ctx.fulfill(record, action); };
    const cancel = el('button', 'btn btn-secondary btn-sm', '取消');
    cancel.type = 'button';
    cancel.onclick = () => { state.confirmation = null; ctx.render(); };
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
    if (state.sortMode === 'expiring') {
      copy.sort((a, b) => (a.state.remaining ?? 999999) - (b.state.remaining ?? 999999));
    } else if (state.sortMode === 'amount') {
      const val = (r: IssuedLicenseRecord) => r.payment ? r.payment.amount_minor * (r.payment.currency === 'USD' ? 7 : 1) : 0;
      copy.sort((a, b) => val(b.record) - val(a.record));
    } else {
      copy.sort((a, b) => b.record.issued_at - a.record.issued_at);
    }
    return copy;
  };

  const renderMatches = () => {
    matches.replaceChildren();
    const filtered = sortRows(ledger.rows.filter(({ record: item, state: rowState }) => {
      if (!rowState.matches[state.filter]) return false;
      if (!state.searchQuery) return true;
      return [item.license_id, item.display_name, item.billing_email, item.order_ref, item.note, item.tier, item.owner_user_id]
        .filter(Boolean)
        .some(v => String(v).toLowerCase().includes(state.searchQuery));
    }));

    if (!filtered.length) {
      const empty = !data.issued.length
        ? '还没有签发记录。请先在收款端核实订单和买家，再到上方工作台签发首份授权。'
        : state.filter === 'pending' && !state.searchQuery
          ? '当前没有待交付的授权。'
          : '没有匹配记录，请调整筛选或搜索条件。';
      matches.append(el('p', 'sc-card-desc', empty));
      return;
    }

    const tableWrap = el('div', 'sc-table-wrap');
    const table = el('table', 'settings-table');
    const thead = doc.createElement('thead');
    const headerRow = doc.createElement('tr');
    for (const heading of ['订单与收款', '客户与授权', '有效期至', '状态', '操作']) {
      headerRow.append(el('th', '', heading));
    }
    thead.append(headerRow);
    const tbody = doc.createElement('tbody');

    for (const { record: item, state: rowState } of filtered) {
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
      if (rowState.remaining != null) {
        const remBadge = el(
          'span',
          'sc-badge ' + (rowState.remaining <= 30 ? 'sc-badge--warn' : 'sc-badge--muted'),
          '剩余 ' + rowState.remaining + ' 天',
        );
        remBadge.style.marginTop = '4px';
        remBadge.style.display = 'inline-flex';
        td3.append(doc.createElement('br'), remBadge);
      }
      if (rowState.status === '宽限期') td3.append(el('p', 'sc-card-desc', '宽限至 ' + fmtDate(item.grace_until)));

      const td4 = doc.createElement('td');
      const badgeTone = !rowState.active
        ? 'revoked'
        : rowState.pending
          ? 'warn'
          : rowState.expiringSoon
            ? 'brass'
            : 'ok';
      td4.append(el('span', `sc-badge sc-badge--${badgeTone}`, rowState.label));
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
        state.drawerOrderId = item.license_id;
        state.drawerCustomerId = null;
        state.drawerOutreach = rowState.expiringSoon ? 'renewal_zh' : rowState.trial ? 'trial_zh' : 'delivery_zh';
        ctx.render();
      });
      rowBtns.append(detailBtn);

      const cpBtn = el('button', 'btn btn-secondary btn-sm', '复制码');
      cpBtn.type = 'button';
      cpBtn.addEventListener('click', () => { void copyText(item.token).then(ctx.copied); });
      const msgBtn = el('button', 'btn btn-secondary btn-sm', '发货话术');
      msgBtn.type = 'button';
      msgBtn.addEventListener('click', () => { void copyText(buildCustomerDeliveryMessage(item, 'zh')).then(ctx.copied); });
      const revBtn = el('button', 'btn btn-secondary btn-sm', item.revoked ? '恢复' : '吊销');
      revBtn.type = 'button';
      revBtn.disabled = state.busy;
      revBtn.dataset.studioRevokeId = item.license_id;
      revBtn.addEventListener('click', () => { void ctx.handleToggleRevoke(item.license_id, item.revoked); });
      cpBtn.disabled = msgBtn.disabled = state.busy || !rowState.active;
      if (rowState.active) {
        if (rowState.pending) msgBtn.className = 'btn btn-primary btn-sm';
        rowBtns.append(msgBtn, cpBtn);
      }

      const confirmAction = (action: Fulfillment, label: string) => {
        const button = el('button', 'btn btn-secondary btn-sm', label);
        button.dataset.orderAction = action;
        button.type = 'button';
        button.disabled = state.busy;
        button.onclick = () => {
          state.notice = null;
          state.confirmation = { record: item, action };
          ctx.render();
          parent.ownerDocument.querySelector<HTMLElement>('[data-confirm-order]')?.focus();
        };
        rowBtns.append(button);
      };
      if (rowState.pending) confirmAction('delivered', '记录交付');
      if (rowState.canRenew) {
        const renew = el('button', 'btn btn-secondary btn-sm', '续期');
        renew.type = 'button';
        renew.dataset.orderRenew = item.license_id;
        renew.disabled = state.busy;
        renew.onclick = () => ctx.startRenewal(item);
        rowBtns.append(renew);
      }
      if (!item.refunded_at) rowBtns.append(revBtn);
      else rowBtns.append(el('span', 'sc-card-desc', '已永久吊销'));
      if (rowState.canRefund) confirmAction('refunded', '记录全额退款');

      td5.append(rowBtns);
      tr.append(td1, td2, td3, td4, td5);
      tbody.append(tr);
    }

    table.append(thead, tbody);
    tableWrap.append(table);
    matches.append(tableWrap);
  };

  search.addEventListener('input', () => {
    state.searchQuery = search.value.trim().toLowerCase();
    renderMatches();
  });
  renderMatches();
  parent.append(ledgerCard);
}

export function renderCustomersView(ctx: StudioConsoleContext, parent: HTMLElement, data: AdminOverview): void {
  const { state, el } = ctx;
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
  searchInput.value = state.customerSearch;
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
    const btn = el('button', 'btn btn-sm ' + (state.customerSegment === key ? 'btn-primary' : 'btn-secondary'), `${label} ${cnt}`);
    btn.type = 'button';
    btn.dataset.customerSegment = key;
    btn.addEventListener('click', () => {
      state.customerSegment = key;
      ctx.render();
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
    const pred = segDefs.find(([k]) => k === state.customerSegment)?.[2] ?? (() => true);
    const filtered = profiles.filter(p => {
      if (!pred(p)) return false;
      if (!state.customerSearch) return true;
      return [p.name, p.email, p.ownerId, p.highestTier].some(v => v.toLowerCase().includes(state.customerSearch));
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
        state.drawerCustomerId = p.id;
        state.drawerOrderId = null;
        ctx.render();
      });
      const buyBtn = el('button', 'btn btn-secondary btn-sm', '新发 / 增购');
      buyBtn.type = 'button';
      buyBtn.addEventListener('click', () => ctx.prefillForCustomer(p));
      btns.append(openBtn, buyBtn);

      item.append(cHead, stats, metaLine, btns);
      grid.append(item);
    }
    gridHost.append(grid);
  };

  searchInput.addEventListener('input', () => {
    state.customerSearch = searchInput.value.trim().toLowerCase();
    renderCards();
  });
  renderCards();
  parent.append(card);
}

export function renderInspectorView(ctx: StudioConsoleContext, parent: HTMLElement, data: AdminOverview): void {
  const { state, el } = ctx;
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
      state.inspectorInput = data.issued[0].token;
      ctx.render();
    });
    tools.append(sampleBtn);
  }
  if (state.inspectorInput) {
    const clearBtn = el('button', 'btn btn-secondary btn-sm', '清空');
    clearBtn.type = 'button';
    clearBtn.addEventListener('click', () => {
      state.inspectorInput = '';
      ctx.render();
    });
    tools.append(clearBtn);
  }
  head.append(copy, tools);

  const textarea = el('textarea', 'settings-input');
  textarea.rows = 3;
  textarea.placeholder = '粘贴以 tofu.license.v1. 开头的离线授权码…';
  textarea.value = state.inspectorInput;
  textarea.dataset.tokenInspectorInput = 'true';

  const reportHost = el('div', '');
  reportHost.dataset.tokenInspectorReport = 'true';

  const renderReport = () => {
    reportHost.replaceChildren();
    const report = decodeLicenseToken(state.inspectorInput, data);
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
        state.drawerOrderId = rec.license_id;
        state.drawerCustomerId = null;
        ctx.render();
      });
      const copyZh = el('button', 'btn btn-secondary btn-sm', '复制中文发货话术');
      copyZh.type = 'button';
      copyZh.addEventListener('click', () => { void copyText(buildCustomerDeliveryMessage(rec, 'zh')).then(ctx.copied); });
      const revBtn = el('button', 'btn btn-danger-ghost btn-sm', rec.revoked ? '恢复该授权' : '吊销该授权');
      revBtn.type = 'button';
      revBtn.disabled = state.busy || Boolean(rec.refunded_at);
      revBtn.addEventListener('click', () => { void ctx.handleToggleRevoke(rec.license_id, rec.revoked); });
      actionRow.append(openOrder, copyZh, revBtn);
      statusBox.append(actionRow);
    }

    reportHost.append(statusBox);
  };

  textarea.addEventListener('input', () => {
    state.inspectorInput = textarea.value;
    renderReport();
  });

  card.append(head, textarea, reportHost);
  renderReport();
  parent.append(card);
}

export function renderDeployView(ctx: StudioConsoleContext, parent: HTMLElement): void {
  const { doc, ports, state, el } = ctx;
  const overview = state.overview;
  const pubKeys = overview?.trusted_public_keys.join(',') ?? '';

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
      void copyText(pubKeys).then(ok => ctx.setNotice(ok ? 'ok' : 'error', ok ? '已复制公钥值，请直接贴进 GitHub 变量的 Value 框。' : '剪贴板不可用，请手动复制。'));
    });
    const cpName = el('button', 'btn btn-secondary btn-sm', '复制变量名');
    cpName.type = 'button';
    cpName.addEventListener('click', () => {
      void copyText('TOFU_DISTRIBUTION_PUBLIC_KEYS').then(ctx.copied);
    });
    guiBtns.append(cpRaw, cpName);
  }
  guiBtns.append(
    ctx.externalLink(GITHUB_VARIABLES_URL, '打开 GitHub 变量设置页 ↗'),
    ctx.externalLink(GITHUB_DESKTOP_WORKFLOW_URL, '打开桌面端打包页 ↗'),
    ctx.externalLink(GITHUB_RELEASES_NEW_URL, '去 GitHub 发新版本 ↗'),
  );
  guiCard.append(steps, guiBtns);
  parent.append(guiCard);

  const doneCount = LAUNCH_STEPS.filter(s => state.checklist[s.id]).length;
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
    cb.checked = Boolean(state.checklist[step.id]);
    cb.addEventListener('change', () => {
      state.checklist[step.id] = cb.checked;
      saveChecklist(state.checklist);
      ctx.render();
    });
    const copy = el('div');
    copy.append(el('strong', '', step.title), el('p', 'sc-card-desc', step.detail));
    row.append(cb, copy);
    list.append(row);
  }
  checkCard.append(checkHead, prog, list);
  parent.append(checkCard);

  if (!overview) return;

  const exportCard = el('section', 'sc-card');
  exportCard.append(
    el('h3', 'sc-card-title', '财务对账与离线吊销同步'),
    el('p', 'sc-card-desc', '导出不含客户隐私与激活码的纯核款 CSV 对账，或复制当前吊销证书列表供离线节点同步。'),
  );
  const expRow = el('div', 'sc-btn-row');
  const salesBtn = el('button', 'btn btn-secondary btn-sm', '导出核款对账 CSV');
  salesBtn.type = 'button';
  salesBtn.disabled = !overview.issued.some(r => r.payment);
  salesBtn.addEventListener('click', () => ctx.downloadCsv(buildSalesCsv(overview.issued), 'tofu-receipts.csv'));
  const allBtn = el('button', 'btn btn-secondary btn-sm', '导出全量码池 CSV');
  allBtn.type = 'button';
  allBtn.disabled = overview.issued.length === 0;
  allBtn.addEventListener('click', () => ctx.downloadCsv(buildCsvExport(overview.issued), 'tofu-all-issued-licenses.csv'));
  const revJsonBtn = el('button', 'btn btn-secondary btn-sm', `复制吊销列表 JSON (${overview.revoked_ids.length})`);
  revJsonBtn.type = 'button';
  revJsonBtn.addEventListener('click', () => {
    void copyText(JSON.stringify({ revoked_ids: overview.revoked_ids }, null, 2)).then(ctx.copied);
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
    void copyText(envContent).then(ctx.copied);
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
    backBtn.disabled = state.busy;
    backBtn.dataset.studioSwitchOpen = 'true';
    backBtn.addEventListener('click', () => {
      void ports.setAuthMode?.('open').then(() => ctx.refresh()).catch(err => {
        ctx.setNotice('error', err instanceof Error ? err.message : '切换失败');
      });
    });
    modeFold.append(backBtn);
    parent.append(modeFold);
  }
}
