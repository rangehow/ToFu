/**
 * Slide-over Order & Customer 360 drawer for the ToFu Studio Admin Console.
 * Binds Escape dismissal on `ownerDocument` while open so keyboard Escape works
 * regardless of which element currently holds focus.
 */
import { subscriptionLedger } from '../subscriptions';
import {
  buildCustomerProfiles,
  buildRenewalReminderMessage,
  buildTrialConversionMessage,
  formatMoney,
  inferChannel,
} from '../analytics';
import { copyTextToClipboard as copyText } from '../../core/clipboard';
import {
  buildCustomerDeliveryMessage,
  fmtDate,
  fmtDateDay,
  type AdminOverview,
  type OutreachKind,
  type StudioConsoleContext,
} from './types';

export function renderDrawer(ctx: StudioConsoleContext, parent: HTMLElement, data: AdminOverview): void {
  const { doc, state, el } = ctx;
  ctx.registerDrawerCleanup(null);
  if (!state.drawerOrderId && !state.drawerCustomerId) return;

  const closeDrawer = () => {
    ctx.registerDrawerCleanup(null);
    state.drawerOrderId = null;
    state.drawerCustomerId = null;
    ctx.render();
  };

  const onDocumentKeyDown = (event: KeyboardEvent) => {
    if (event.key === 'Escape') {
      event.preventDefault();
      closeDrawer();
    }
  };
  doc.addEventListener('keydown', onDocumentKeyDown);
  ctx.registerDrawerCleanup(() => {
    doc.removeEventListener('keydown', onDocumentKeyDown);
  });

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

  if (state.drawerOrderId) {
    const ledger = subscriptionLedger(data);
    const row = ledger.rows.find(r => r.record.license_id === state.drawerOrderId);
    if (!row) {
      ctx.registerDrawerCleanup(null);
      state.drawerOrderId = null;
      return;
    }
    const { record, state: rowState } = row;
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

    const pass = el('div', 'sc-pass-card');
    const pTop = el('div', 'sc-pass-top');
    pTop.append(
      el('span', 'sc-pass-brand', 'SIGNED LICENSE RECORD'),
      el('span', 'sc-badge ' + (rowState.active ? 'sc-badge--ok' : 'sc-badge--revoked'), rowState.label),
    );
    const pMeta = el('div', 'sc-pass-meta');
    const addKv = (k: string, v: string) => {
      const box = el('div', 'sc-pass-kv');
      box.append(el('span', '', k), el('strong', '', v));
      pMeta.append(box);
    };
    addKv('客户邮箱', record.billing_email || '未填写');
    addKv('席位 / 设备', `${record.seats} 席 · 设备上限 ${record.max_devices ?? '无限制'}`);
    addKv('有效期至', `${fmtDateDay(record.expires_at)}${rowState.remaining != null ? `（剩 ${rowState.remaining} 天）` : ''}`);
    addKv('实收金额', record.payment ? formatMoney(record.payment.currency, BigInt(record.payment.amount_minor)) : '未记收款（试用/库存）');
    pass.append(pTop, pMeta);
    dBody.append(pass);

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
    else if (rowState.pending) addStep('等待交付客户', '请尽快复制下方发货话术发给买家');
    if (record.expires_at) addStep(rowState.active ? '计划到期时间' : '已过到期时间', fmtDate(record.expires_at));
    if (record.refunded_at) addStep('已记录全额退款并永久吊销', fmtDate(record.refunded_at));
    else if (record.revoked) addStep('当前处于吊销状态', '可随时恢复或同步吊销列表');
    dBody.append(tlTitle, tl);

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
      const b = el('button', 'btn btn-sm ' + (state.drawerOutreach === k ? 'btn-primary' : 'btn-secondary'), lbl);
      b.type = 'button';
      b.addEventListener('click', () => {
        state.drawerOutreach = k;
        ctx.render();
      });
      msgTabs.append(b);
    }
    const msgText = state.drawerOutreach === 'delivery_zh'
      ? buildCustomerDeliveryMessage(record, 'zh')
      : state.drawerOutreach === 'delivery_en'
        ? buildCustomerDeliveryMessage(record, 'en')
        : state.drawerOutreach === 'renewal_zh'
          ? buildRenewalReminderMessage(record, rowState.remaining, 'zh')
          : state.drawerOutreach === 'renewal_en'
            ? buildRenewalReminderMessage(record, rowState.remaining, 'en')
            : buildTrialConversionMessage(record, rowState.remaining);
    const msgArea = el('textarea', 'sc-msg-box');
    msgArea.readOnly = true;
    msgArea.value = msgText;
    const copyMsgBtn = el('button', 'btn btn-primary btn-sm', '一键复制当前话术');
    copyMsgBtn.type = 'button';
    copyMsgBtn.addEventListener('click', () => { void copyText(msgArea.value).then(ctx.copied); });
    const copyTokenBtn = el('button', 'btn btn-secondary btn-sm', '仅复制授权码');
    copyTokenBtn.type = 'button';
    copyTokenBtn.addEventListener('click', () => { void copyText(record.token).then(ctx.copied); });
    const msgActions = el('div', 'sc-btn-row');
    msgActions.append(copyMsgBtn, copyTokenBtn);
    msgSection.append(msgTabs, msgArea, msgActions);
    dBody.append(msgSection);

    const ops = el('div', 'sc-btn-row');
    if (rowState.pending) {
      const deliv = el('button', 'btn btn-emerald btn-sm', '确认已交付');
      deliv.type = 'button';
      deliv.disabled = state.busy;
      deliv.addEventListener('click', () => { void ctx.fulfill(record, 'delivered'); });
      ops.append(deliv);
    }
    if (rowState.canRenew) {
      const renewBtn = el('button', 'btn btn-primary btn-sm', '发起续期');
      renewBtn.type = 'button';
      renewBtn.disabled = state.busy;
      renewBtn.addEventListener('click', () => ctx.startRenewal(record));
      ops.append(renewBtn);
    }
    if (!record.refunded_at) {
      const revBtn = el('button', 'btn btn-danger-ghost btn-sm', record.revoked ? '恢复授权' : '吊销授权');
      revBtn.type = 'button';
      revBtn.disabled = state.busy;
      revBtn.addEventListener('click', () => { void ctx.handleToggleRevoke(record.license_id, record.revoked); });
      ops.append(revBtn);
    }
    dBody.append(ops);
    drawer.append(dHead, dBody);
  } else if (state.drawerCustomerId) {
    const profiles = buildCustomerProfiles(data);
    const profile = profiles.find(p => p.id === state.drawerCustomerId);
    if (!profile) {
      ctx.registerDrawerCleanup(null);
      state.drawerCustomerId = null;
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
    addOrderBtn.addEventListener('click', () => ctx.prefillForCustomer(profile));
    topActions.append(addOrderBtn);
    dBody.append(stats, topActions, el('h4', 'sc-card-title', `历史授权记录 (${profile.records.length})`));

    for (const { record, state: rowState } of profile.records) {
      const rowCard = el('div', 'sc-card');
      const rHead = el('div', 'sc-card-head');
      const rCopy = el('div');
      rCopy.append(
        el('strong', '', `${record.order_ref || '未关联订单'} · ${record.tier.toUpperCase()} (${record.seats} 席)`),
        el('p', 'sc-card-desc', `${record.license_id} · 签发 ${fmtDateDay(record.issued_at)} · 到期 ${fmtDateDay(record.expires_at)}`),
      );
      rHead.append(rCopy, el('span', 'sc-badge ' + (rowState.active ? 'sc-badge--ok' : 'sc-badge--revoked'), rowState.label));
      const rBtns = el('div', 'sc-btn-row');
      const inspect = el('button', 'btn btn-secondary btn-sm', '查看证书与话术');
      inspect.type = 'button';
      inspect.addEventListener('click', () => {
        state.drawerCustomerId = null;
        state.drawerOrderId = record.license_id;
        ctx.render();
      });
      rBtns.append(inspect);
      if (rowState.canRenew) {
        const rn = el('button', 'btn btn-primary btn-sm', '续期');
        rn.type = 'button';
        rn.addEventListener('click', () => ctx.startRenewal(record));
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
