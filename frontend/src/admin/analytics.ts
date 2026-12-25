/** Pure operational intelligence, CRM aggregation, smart order parsing, and
 * offline token inspection for the ToFu Studio Commercial Command Center.
 *
 * Every function here is deterministic, side-effect free, and operates on the
 * authoritative `AdminOverview` snapshot returned by `tofu-front-host`.
 * Exact minor-unit integer arithmetic (`bigint`) is used for every monetary
 * calculation so currencies never mix and unpriced inventory never inflates
 * reported sales.
 */

import offers from '../../../contracts/commercial_offers_v1.json';
import type { AdminOverview, IssuedLicenseRecord } from './studio-console';
import { subscriptionLedger, type LedgerRow } from './subscriptions';

export type CurrencyCode = 'CNY' | 'USD';

export interface ChannelMeta {
  id: 'wechat_alipay' | 'overseas_mor' | 'lab_direct' | 'afdian' | 'trial_gift' | 'manual_other';
  label: string;
  color: string;
}

const CHANNEL_CATALOG: Record<ChannelMeta['id'], ChannelMeta> = {
  wechat_alipay: { id: 'wechat_alipay', label: '微信 / 支付宝直连', color: '#45c493' },
  overseas_mor: { id: 'overseas_mor', label: '海外 MoR (美元)', color: '#6ea8fe' },
  lab_direct: { id: 'lab_direct', label: '高校课题组 / 对公', color: '#dca858' },
  afdian: { id: 'afdian', label: '爱发电 (历史渠道)', color: '#a78bfa' },
  manual_other: { id: 'manual_other', label: '其他人工核款', color: '#38bdf8' },
  trial_gift: { id: 'trial_gift', label: '试用 / 赠码库存', color: '#64748b' },
};

const TIER_COLORS: Record<IssuedLicenseRecord['tier'], { label: string; color: string }> = {
  pro: { label: 'Studio Pro', color: '#dca858' },
  lab: { label: 'Research Lab', color: '#45c493' },
  enterprise: { label: 'Enterprise', color: '#6ea8fe' },
};

export function formatMoney(currency: CurrencyCode, minor: bigint): string {
  const amount = minor < 0n ? -minor : minor;
  return `${minor < 0n ? '-' : ''}${currency === 'CNY' ? '¥' : '$'}${(amount / 100n).toLocaleString('en-US')}.${String(amount % 100n).padStart(2, '0')}`;
}

export function inferChannel(record: IssuedLicenseRecord): ChannelMeta {
  if (!record.payment) return CHANNEL_CATALOG.trial_gift;
  const ref = (record.order_ref ?? '').trim().toUpperCase();
  const note = (record.note ?? '').toLowerCase();
  if (record.payment_source === 'afdian' || ref.startsWith('AFD')) {
    return CHANNEL_CATALOG.afdian;
  }
  if (
    ref.startsWith('WX')
    || ref.startsWith('ALI')
    || ref.startsWith('ZFB')
    || note.includes('微信')
    || note.includes('支付宝')
    || note.includes('wechat')
    || note.includes('alipay')
  ) {
    return CHANNEL_CATALOG.wechat_alipay;
  }
  if (
    record.payment.currency === 'USD'
    || ref.startsWith('MOR')
    || ref.startsWith('LS')
    || ref.startsWith('CREEM')
    || ref.startsWith('PADDLE')
    || ref.startsWith('STRIPE')
    || note.includes('mor')
    || note.includes('creem')
    || note.includes('lemon')
    || note.includes('paddle')
    || note.includes('stripe')
  ) {
    return CHANNEL_CATALOG.overseas_mor;
  }
  if (
    record.tier === 'lab'
    || record.tier === 'enterprise'
    || ref.startsWith('LAB')
    || ref.startsWith('ENT')
    || ref.startsWith('PO')
    || note.includes('课题组')
    || note.includes('对公')
    || note.includes('发票')
  ) {
    return CHANNEL_CATALOG.lab_direct;
  }
  return CHANNEL_CATALOG.manual_other;
}

export interface CurrencyTotals {
  currency: CurrencyCode;
  grossMinor: bigint;
  refundedMinor: bigint;
  netMinor: bigint;
  costMinor: bigint;
  profitMinor: bigint;
  paidCount: number;
  refundedCount: number;
  missingCostCount: number;
  refundRatePct: number;
}

export interface TierBreakdownItem {
  tier: IssuedLicenseRecord['tier'];
  label: string;
  color: string;
  activeCount: number;
  activeSeats: number;
  totalCount: number;
  cnyNetMinor: bigint;
  usdNetMinor: bigint;
}

export interface ChannelBreakdownItem extends ChannelMeta {
  count: number;
  cnyNetMinor: bigint;
  usdNetMinor: bigint;
}

export interface FinancialSummary {
  cny: CurrencyTotals;
  usd: CurrencyTotals;
  totalActiveLicenses: number;
  totalActiveSeats: number;
  totalPaidOrders: number;
  deliveredPaidOrders: number;
  pendingDeliveryCount: number;
  expiringSoonCount: number;
  activeTrialCount: number;
  lapsedCount: number;
  deliveryRatePct: number;
  tierBreakdown: TierBreakdownItem[];
  channelBreakdown: ChannelBreakdownItem[];
}

function currencyTotals(issued: readonly IssuedLicenseRecord[], currency: CurrencyCode): CurrencyTotals {
  let grossMinor = 0n;
  let refundedMinor = 0n;
  let costMinor = 0n;
  let paidCount = 0;
  let refundedCount = 0;
  let missingCostCount = 0;

  for (const r of issued) {
    if (r.payment?.currency !== currency) continue;
    paidCount += 1;
    const amt = BigInt(r.payment.amount_minor);
    grossMinor += amt;
    if (r.refunded_at) {
      refundedMinor += amt;
      refundedCount += 1;
    }
    if (r.payment.cost_minor == null) {
      missingCostCount += 1;
    } else {
      costMinor += BigInt(r.payment.cost_minor);
    }
  }

  const netMinor = grossMinor - refundedMinor;
  const profitMinor = netMinor - costMinor;
  const refundRatePct = paidCount > 0 ? Math.round((refundedCount / paidCount) * 1000) / 10 : 0;
  return {
    currency,
    grossMinor,
    refundedMinor,
    netMinor,
    costMinor,
    profitMinor,
    paidCount,
    refundedCount,
    missingCostCount,
    refundRatePct,
  };
}

export function computeFinancialSummary(overview: AdminOverview): FinancialSummary {
  const ledger = subscriptionLedger(overview);
  const cny = currencyTotals(overview.issued, 'CNY');
  const usd = currencyTotals(overview.issued, 'USD');

  const tierMap = new Map<IssuedLicenseRecord['tier'], TierBreakdownItem>(
    (['pro', 'lab', 'enterprise'] as const).map(tier => [tier, {
      tier,
      label: TIER_COLORS[tier].label,
      color: TIER_COLORS[tier].color,
      activeCount: 0,
      activeSeats: 0,
      totalCount: 0,
      cnyNetMinor: 0n,
      usdNetMinor: 0n,
    }]),
  );

  const channelMap = new Map<ChannelMeta['id'], ChannelBreakdownItem>();
  let totalActiveLicenses = 0;
  let totalActiveSeats = 0;
  let totalPaidOrders = 0;
  let deliveredPaidOrders = 0;

  for (const { record, state } of ledger.rows) {
    const tierRow = tierMap.get(record.tier);
    if (tierRow) {
      tierRow.totalCount += 1;
      if (state.active) {
        tierRow.activeCount += 1;
        tierRow.activeSeats += record.seats;
      }
      if (record.payment && !record.refunded_at) {
        if (record.payment.currency === 'CNY') tierRow.cnyNetMinor += BigInt(record.payment.amount_minor);
        else tierRow.usdNetMinor += BigInt(record.payment.amount_minor);
      }
    }
    if (state.active) {
      totalActiveLicenses += 1;
      totalActiveSeats += record.seats;
    }
    if (state.paid && !record.refunded_at && !record.revoked) {
      totalPaidOrders += 1;
      if (record.delivered_at) deliveredPaidOrders += 1;
    }

    const ch = inferChannel(record);
    let chRow = channelMap.get(ch.id);
    if (!chRow) {
      chRow = { ...ch, count: 0, cnyNetMinor: 0n, usdNetMinor: 0n };
      channelMap.set(ch.id, chRow);
    }
    chRow.count += 1;
    if (record.payment && !record.refunded_at) {
      if (record.payment.currency === 'CNY') chRow.cnyNetMinor += BigInt(record.payment.amount_minor);
      else chRow.usdNetMinor += BigInt(record.payment.amount_minor);
    }
  }

  const deliveryRatePct = totalPaidOrders > 0 ? Math.round((deliveredPaidOrders / totalPaidOrders) * 100) : 100;
  const channelBreakdown = [...channelMap.values()].sort((a, b) => b.count - a.count);
  const tierBreakdown = [...tierMap.values()];

  return {
    cny,
    usd,
    totalActiveLicenses,
    totalActiveSeats,
    totalPaidOrders,
    deliveredPaidOrders,
    pendingDeliveryCount: ledger.counts.pending,
    expiringSoonCount: ledger.counts.expiringSoon,
    activeTrialCount: ledger.counts.trial,
    lapsedCount: ledger.counts.lapsed,
    deliveryRatePct,
    tierBreakdown,
    channelBreakdown,
  };
}

export type TrendRange = '30d' | '90d' | 'all';
export type TrendMetric = 'cny' | 'usd' | 'count';

export interface TrendBucket {
  label: string;
  fullLabel: string;
  value: number;
  count: number;
  minor: bigint;
}

function shortDay(unixSec: number): string {
  const d = new Date(unixSec * 1000);
  return `${d.getUTCMonth() + 1}/${d.getUTCDate()}`;
}

function shortMonth(unixSec: number): string {
  const d = new Date(unixSec * 1000);
  return `${String(d.getUTCFullYear()).slice(-2)}/${String(d.getUTCMonth() + 1).padStart(2, '0')}`;
}

export function buildTrendSeries(
  overview: AdminOverview,
  range: TrendRange,
  metric: TrendMetric,
): TrendBucket[] {
  const now = overview.as_of ?? Math.floor(Date.now() / 1000);
  const daySec = 86400;

  let bucketCount = 10;
  let bucketSpanSec = 3 * daySec;
  let startSec = now - 30 * daySec;

  if (range === '90d') {
    bucketCount = 13;
    bucketSpanSec = 7 * daySec;
    startSec = now - bucketCount * bucketSpanSec;
  } else if (range === 'all') {
    const earliest = overview.issued.reduce((min, r) => Math.min(min, r.issued_at), now);
    const span = Math.max(30 * daySec, now - earliest);
    if (span <= 45 * daySec) {
      bucketCount = 10;
      bucketSpanSec = Math.ceil(span / bucketCount);
      startSec = now - bucketCount * bucketSpanSec;
    } else if (span <= 150 * daySec) {
      bucketCount = 12;
      bucketSpanSec = Math.ceil(span / bucketCount);
      startSec = now - bucketCount * bucketSpanSec;
    } else {
      bucketCount = 12;
      bucketSpanSec = Math.ceil(span / bucketCount);
      startSec = now - bucketCount * bucketSpanSec;
    }
  }

  const buckets: TrendBucket[] = Array.from({ length: bucketCount }, (_, idx) => {
    const bStart = startSec + idx * bucketSpanSec;
    const bEnd = bStart + bucketSpanSec;
    const label = bucketSpanSec >= 25 * daySec ? shortMonth(bStart) : shortDay(bEnd);
    const fullLabel = `${shortDay(bStart)} – ${shortDay(bEnd)}`;
    return { label, fullLabel, value: 0, count: 0, minor: 0n };
  });

  for (const r of overview.issued) {
    if (r.issued_at < startSec || r.issued_at > now + daySec) continue;
    const rawIdx = Math.floor((r.issued_at - startSec) / bucketSpanSec);
    const idx = Math.max(0, Math.min(bucketCount - 1, rawIdx));
    const bucket = buckets[idx];
    if (metric === 'count') {
      bucket.count += 1;
      bucket.value += 1;
    } else if (metric === 'cny' && r.payment?.currency === 'CNY' && !r.refunded_at) {
      bucket.count += 1;
      bucket.minor += BigInt(r.payment.amount_minor);
      bucket.value = Number(bucket.minor) / 100;
    } else if (metric === 'usd' && r.payment?.currency === 'USD' && !r.refunded_at) {
      bucket.count += 1;
      bucket.minor += BigInt(r.payment.amount_minor);
      bucket.value = Number(bucket.minor) / 100;
    }
  }

  return buckets;
}

export function buildSparklineValues(overview: AdminOverview, metric: TrendMetric): number[] {
  return buildTrendSeries(overview, '30d', metric).map(b => b.value);
}

export type CustomerLifecycle =
  | 'pending'
  | 'expiring_soon'
  | 'active'
  | 'trial'
  | 'lapsed'
  | 'refunded'
  | 'revoked';

export interface CustomerProfile {
  id: string;
  name: string;
  email: string;
  ownerId: string;
  initials: string;
  highestTier: IssuedLicenseRecord['tier'];
  activeSeats: number;
  totalLicenses: number;
  renewalCount: number;
  paidOrderCount: number;
  cnyNetMinor: bigint;
  usdNetMinor: bigint;
  lifecycle: CustomerLifecycle;
  lifecycleLabel: string;
  nearestExpiryAt: number | null;
  remainingDays: number | null;
  latestRecord: IssuedLicenseRecord;
  records: LedgerRow[];
}

const TIER_RANK: Record<IssuedLicenseRecord['tier'], number> = {
  pro: 1,
  lab: 2,
  enterprise: 3,
};

function customerInitials(name: string): string {
  const clean = name.trim();
  if (!clean) return 'TF';
  if (/[\u4e00-\u9fa5]/.test(clean)) return clean.slice(0, 2);
  const parts = clean.split(/[\s._-]+/).filter(Boolean);
  if (parts.length >= 2) return (parts[0][0] + parts[1][0]).toUpperCase();
  return clean.slice(0, 2).toUpperCase();
}

export function buildCustomerProfiles(overview: AdminOverview): CustomerProfile[] {
  const ledger = subscriptionLedger(overview);
  if (ledger.rows.length === 0) return [];

  // Union-Find so renewed chains, shared emails, and shared owner IDs cluster into one customer.
  const parent = ledger.rows.map((_, i) => i);
  const find = (i: number): number => {
    while (parent[i] !== i) {
      parent[i] = parent[parent[i]];
      i = parent[i];
    }
    return i;
  };
  const unite = (a: number, b: number) => {
    const ra = find(a);
    const rb = find(b);
    if (ra !== rb) parent[rb] = ra;
  };

  const byLicenseId = new Map<string, number>();
  const byEmail = new Map<string, number>();
  const byOwner = new Map<string, number>();

  ledger.rows.forEach(({ record }, idx) => {
    byLicenseId.set(record.license_id, idx);
    const email = (record.billing_email ?? '').trim().toLowerCase();
    if (email) {
      const prev = byEmail.get(email);
      if (prev != null) unite(prev, idx);
      else byEmail.set(email, idx);
    }
    const owner = record.owner_user_id.trim().toLowerCase();
    if (owner) {
      const prev = byOwner.get(owner);
      if (prev != null) unite(prev, idx);
      else byOwner.set(owner, idx);
    }
  });

  ledger.rows.forEach(({ record }, idx) => {
    if (record.renewed_from) {
      const prev = byLicenseId.get(record.renewed_from);
      if (prev != null) unite(prev, idx);
    }
  });

  const groups = new Map<number, LedgerRow[]>();
  ledger.rows.forEach((row, idx) => {
    const root = find(idx);
    const list = groups.get(root);
    if (list) list.push(row);
    else groups.set(root, [row]);
  });

  const profiles: CustomerProfile[] = [];
  for (const rows of groups.values()) {
    rows.sort((a, b) => b.record.issued_at - a.record.issued_at);
    const latest = rows[0].record;
    const name = rows.find(r => r.record.display_name)?.record.display_name || latest.owner_user_id;
    const email = rows.find(r => r.record.billing_email)?.record.billing_email || '';

    let highestTier: IssuedLicenseRecord['tier'] = latest.tier;
    let activeSeats = 0;
    let renewalCount = 0;
    let paidOrderCount = 0;
    let cnyNetMinor = 0n;
    let usdNetMinor = 0n;
    let nearestExpiryAt: number | null = null;
    let remainingDays: number | null = null;

    let hasPending = false;
    let hasExpiringSoon = false;
    let hasActivePaid = false;
    let hasActiveTrial = false;
    let hasLapsed = false;
    let hasRefunded = false;

    for (const { record, state } of rows) {
      if (TIER_RANK[record.tier] > TIER_RANK[highestTier]) highestTier = record.tier;
      if (record.renewed_from && !record.revoked && !record.refunded_at) renewalCount += 1;
      if (record.payment) {
        paidOrderCount += 1;
        if (!record.refunded_at) {
          if (record.payment.currency === 'CNY') cnyNetMinor += BigInt(record.payment.amount_minor);
          else usdNetMinor += BigInt(record.payment.amount_minor);
        }
      }
      if (state.active) {
        activeSeats += record.seats;
        if (record.expires_at != null && (nearestExpiryAt == null || record.expires_at < nearestExpiryAt)) {
          nearestExpiryAt = record.expires_at;
          remainingDays = state.remaining ?? null;
        }
      }
      if (state.pending) hasPending = true;
      if (state.expiringSoon) hasExpiringSoon = true;
      if (state.active && state.paid) hasActivePaid = true;
      if (state.trial) hasActiveTrial = true;
      if (state.matches.lapsed) hasLapsed = true;
      if (record.refunded_at) hasRefunded = true;
    }

    let lifecycle: CustomerLifecycle = 'revoked';
    let lifecycleLabel = '已吊销';
    if (hasPending) {
      lifecycle = 'pending';
      lifecycleLabel = '待发货';
    } else if (hasExpiringSoon) {
      lifecycle = 'expiring_soon';
      lifecycleLabel = '即将到期';
    } else if (hasActivePaid) {
      lifecycle = 'active';
      lifecycleLabel = '活跃付费';
    } else if (hasActiveTrial) {
      lifecycle = 'trial';
      lifecycleLabel = '试用中';
    } else if (hasLapsed) {
      lifecycle = 'lapsed';
      lifecycleLabel = '已到期';
    } else if (hasRefunded) {
      lifecycle = 'refunded';
      lifecycleLabel = '已退款';
    }

    profiles.push({
      id: email || latest.owner_user_id || latest.license_id,
      name,
      email,
      ownerId: latest.owner_user_id,
      initials: customerInitials(name),
      highestTier,
      activeSeats,
      totalLicenses: rows.length,
      renewalCount,
      paidOrderCount,
      cnyNetMinor,
      usdNetMinor,
      lifecycle,
      lifecycleLabel,
      nearestExpiryAt,
      remainingDays,
      latestRecord: latest,
      records: rows,
    });
  }

  const lifecycleWeight: Record<CustomerLifecycle, number> = {
    pending: 0,
    expiring_soon: 1,
    active: 2,
    trial: 3,
    lapsed: 4,
    refunded: 5,
    revoked: 6,
  };

  profiles.sort((a, b) => {
    const lw = lifecycleWeight[a.lifecycle] - lifecycleWeight[b.lifecycle];
    if (lw !== 0) return lw;
    const scoreA = a.cnyNetMinor + a.usdNetMinor * 7n;
    const scoreB = b.cnyNetMinor + b.usdNetMinor * 7n;
    if (scoreA !== scoreB) return scoreA > scoreB ? -1 : 1;
    return b.latestRecord.issued_at - a.latestRecord.issued_at;
  });

  return profiles;
}

export interface SmartInsight {
  id: string;
  severity: 'urgent' | 'opportunity' | 'warning' | 'info';
  badge: string;
  title: string;
  detail: string;
  actionKind: 'filter_pending' | 'filter_expiring' | 'filter_trial' | 'filter_lapsed' | 'open_deploy' | 'copy_renewal' | 'copy_trial';
  actionLabel: string;
  targetRecord?: IssuedLicenseRecord;
  secondaryActionLabel?: string;
}

export function buildSmartInsights(overview: AdminOverview): SmartInsight[] {
  const ledger = subscriptionLedger(overview);
  const insights: SmartInsight[] = [];

  const pendingRows = ledger.rows.filter(r => r.state.pending);
  if (pendingRows.length > 0) {
    const first = pendingRows[0].record;
    const who = first.display_name || first.order_ref || first.license_id;
    insights.push({
      id: 'pending_deliveries',
      severity: 'urgent',
      badge: `紧急 · ${pendingRows.length} 单待发`,
      title: `有 ${pendingRows.length} 笔已核款授权等待交付客户`,
      detail: `最新待发：${who}（${first.tier.toUpperCase()} · ${first.seats} 席）。尽快复制发货话术发给买家并确认交付，避免等待焦虑。`,
      actionKind: 'filter_pending',
      actionLabel: '立即去发货',
      targetRecord: first,
    });
  }

  const expiringRows = ledger.rows
    .filter(r => r.state.expiringSoon)
    .sort((a, b) => (a.state.remaining ?? 999) - (b.state.remaining ?? 999));
  if (expiringRows.length > 0) {
    const top = expiringRows[0];
    const who = top.record.display_name || top.record.owner_user_id;
    insights.push({
      id: 'expiring_soon',
      severity: 'opportunity',
      badge: `续费窗口 · ${expiringRows.length} 位`,
      title: `${expiringRows.length} 份付费授权将在 30 天内到期`,
      detail: `最快到期：${who}（剩余 ${top.state.remaining ?? 0} 天）。提前发送续费提醒与专属续期说明，可显著提升复购率。`,
      actionKind: 'copy_renewal',
      actionLabel: '复制续费话术',
      secondaryActionLabel: '查看全部即将到期',
      targetRecord: top.record,
    });
  }

  const trialRows = ledger.rows
    .filter(r => r.state.trial)
    .sort((a, b) => (a.state.remaining ?? 999) - (b.state.remaining ?? 999));
  if (trialRows.length > 0) {
    const top = trialRows[0];
    const who = top.record.display_name || top.record.owner_user_id;
    insights.push({
      id: 'trial_conversion',
      severity: 'opportunity',
      badge: `转化跟进 · ${trialRows.length} 个试用`,
      title: `${trialRows.length} 个活跃试用授权正在体验中`,
      detail: `重点关注：${who}（${top.record.tier.toUpperCase()} · ${top.record.seats} 席${top.state.remaining != null ? ` · 剩 ${top.state.remaining} 天` : ''}）。主动回访使用痛点并协助转正式版。`,
      actionKind: 'copy_trial',
      actionLabel: '复制回访话术',
      secondaryActionLabel: '筛选试用列表',
      targetRecord: top.record,
    });
  }

  const lapsedPaid = ledger.rows.filter(r => r.state.matches.lapsed && r.state.paid);
  if (lapsedPaid.length > 0) {
    const top = lapsedPaid[0].record;
    insights.push({
      id: 'lapsed_winback',
      severity: 'warning',
      badge: `挽回提醒 · ${lapsedPaid.length} 份`,
      title: `${lapsedPaid.length} 份付费授权已过期或处于宽限期`,
      detail: `例如 ${top.display_name || top.owner_user_id}（${top.order_ref || top.license_id}）。在台账点「续期」可直接衔接新订单顺延授权。`,
      actionKind: 'filter_lapsed',
      actionLabel: '查看已过期订单',
      targetRecord: top,
    });
  }

  const missingCosts = overview.issued.filter(r => r.payment && r.payment.cost_minor == null && !r.refunded_at).length;
  if (missingCosts > 0) {
    insights.push({
      id: 'missing_costs',
      severity: 'info',
      badge: `财务建议`,
      title: `${missingCosts} 笔已核款订单尚未填写渠道费或直接成本`,
      detail: '发码时在「高级参数」填入渠道手续费，系统会自动帮你算出真实税前净利润。',
      actionKind: 'open_deploy',
      actionLabel: '去对账与发布中心',
    });
  }

  return insights;
}

export interface SmartOrderParseResult {
  matchedFields: string[];
  values: {
    presetId?: string;
    display_name?: string;
    billing_email?: string;
    order_ref?: string;
    currency?: '' | 'CNY' | 'USD';
    amount?: string;
    note?: string;
  };
  summary: string;
}

export function parseSmartOrderText(rawText: string): SmartOrderParseResult {
  const text = rawText.trim();
  if (!text) {
    return { matchedFields: [], values: {}, summary: '' };
  }

  const values: SmartOrderParseResult['values'] = {};
  const matchedFields: string[] = [];

  // 1. Email
  const emailMatch = text.match(/[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/);
  if (emailMatch) {
    values.billing_email = emailMatch[0].toLowerCase();
    matchedFields.push('邮箱');
  }

  // 2. Currency + Amount
  const cnyMatch = text.match(/(?:¥|￥|RMB|CNY)\s*([0-9]+(?:,[0-9]{3})*(?:\.[0-9]{1,2})?)/i)
    || text.match(/([0-9]+(?:,[0-9]{3})*(?:\.[0-9]{1,2})?)\s*(?:元|人民币|CNY|RMB)/i);
  const usdMatch = text.match(/(?:\$|USD)\s*([0-9]+(?:,[0-9]{3})*(?:\.[0-9]{1,2})?)/i)
    || text.match(/([0-9]+(?:,[0-9]{3})*(?:\.[0-9]{1,2})?)\s*(?:美元|USD)/i);

  let amountNum: number | null = null;
  if (cnyMatch) {
    const clean = cnyMatch[1].replace(/,/g, '');
    amountNum = Number(clean);
    if (Number.isFinite(amountNum) && amountNum > 0) {
      values.currency = 'CNY';
      values.amount = amountNum.toFixed(2);
      matchedFields.push(`人民币 ¥${values.amount}`);
    }
  } else if (usdMatch) {
    const clean = usdMatch[1].replace(/,/g, '');
    amountNum = Number(clean);
    if (Number.isFinite(amountNum) && amountNum > 0) {
      values.currency = 'USD';
      values.amount = amountNum.toFixed(2);
      matchedFields.push(`美元 $${values.amount}`);
    }
  }

  // 3. Order Reference
  const labeledOrder = text.match(/(?:订单号|交易单号|商户单号|单号|Order(?:\s*(?:ID|#|No\.?))?|Receipt(?:\s*#)?)\s*[:：#]?\s*([A-Za-z0-9_-]{6,48})/i);
  const prefixedOrder = text.match(/\b((?:WX|ALI|ZFB|MOR|LS|CREEM|PADDLE|STRIPE|AFD|LAB|ENT|PO|ord|ch|pi)[-_][A-Za-z0-9_-]{4,40})\b/i);
  const longDigits = text.match(/\b(\d{16,32})\b/);
  const orderFound = labeledOrder?.[1] || prefixedOrder?.[1] || longDigits?.[1];
  if (orderFound) {
    values.order_ref = orderFound.trim();
    matchedFields.push('订单号');
  }

  // 4. Customer / Lab Name
  const nameMatch = text.match(/(?:付款人|买家|客户|姓名|称呼|课题组|学校|单位|Name|Customer|Buyer|From)\s*[:：]\s*([^\n\r,，;；<>()（）]+)/i);
  if (nameMatch) {
    const cleaned = nameMatch[1]
      .replace(/[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}.*$/g, '')
      .replace(/\s*(?:订单号|交易单号|商户单号|单号|Order|Receipt|邮箱|Email|¥|￥|\$|RMB|CNY|USD).*$/i, '')
      .trim()
      .slice(0, 36);
    if (cleaned) {
      values.display_name = cleaned;
      matchedFields.push('客户称呼');
    }
  } else if (values.billing_email) {
    const local = values.billing_email.split('@')[0].replace(/[._-]+/g, ' ').trim();
    if (local.length >= 2) {
      values.display_name = local;
      matchedFields.push('客户称呼(由邮箱推断)');
    }
  }

  // 5. Smart Plan / Preset Inference from commercial_offers_v1.json
  const lower = text.toLowerCase();
  const pro = offers.plans.find(p => p.tier === 'pro');
  const lab = offers.plans.find(p => p.tier === 'lab');
  const near = (a: number | null, b: number | null | undefined, tol: number) =>
    a != null && b != null && Math.abs(a - b) < tol;

  if ((lower.includes('试用') || lower.includes('trial') || lower.includes('pilot')) && amountNum == null) {
    values.presetId = 'lab_pilot';
    values.currency = '';
    values.amount = '';
    matchedFields.push('课题组 14 天试用');
  } else if (lower.includes('企业') || lower.includes('enterprise')) {
    values.presetId = 'enterprise_annual';
    matchedFields.push('企业私有版');
  } else if (
    near(amountNum, lab?.priceCnyYearly, 5)
    || near(amountNum, lab?.priceUsdYearly, 5)
    || lower.includes('课题组')
    || lower.includes('lab')
  ) {
    values.presetId = 'lab_annual';
    matchedFields.push('高校课题组年包');
  } else if (
    near(amountNum, offers.lab.departmentAnnual.CNY, 5)
    || near(amountNum, offers.lab.departmentAnnual.USD, 5)
  ) {
    values.presetId = 'department';
    matchedFields.push('院系年包');
  } else if (
    near(amountNum, pro?.priceCnyMonthly, 2)
    || near(amountNum, pro?.priceUsdMonthly, 2)
  ) {
    values.presetId = 'pro_monthly';
    matchedFields.push('Pro 月卡');
  } else if (
    near(amountNum, offers.studentCny, 2) && values.currency === 'CNY'
  ) {
    values.presetId = 'pro_student';
    matchedFields.push('Pro 学生年卡');
  } else if (
    near(amountNum, pro?.priceCnyYearly, 5)
    || near(amountNum, pro?.priceUsdYearly, 5)
  ) {
    values.presetId = 'pro_annual';
    matchedFields.push('Pro 标准年卡');
  } else if (
    near(amountNum, pro?.earlyBirdCny, 5)
    || near(amountNum, pro?.earlyBirdUsd, 5)
  ) {
    values.presetId = 'pro_earlybird';
    matchedFields.push('Pro 早鸟年卡');
  }

  // Channel note hint
  if (lower.includes('微信') || lower.includes('wechat')) values.note = '微信直连收款 · 智能识别';
  else if (lower.includes('支付宝') || lower.includes('alipay')) values.note = '支付宝直连收款 · 智能识别';
  else if (lower.includes('creem')) values.note = 'Creem MoR · 智能识别';
  else if (lower.includes('lemon')) values.note = 'Lemon Squeezy MoR · 智能识别';
  else if (lower.includes('paddle')) values.note = 'Paddle MoR · 智能识别';
  else if (lower.includes('stripe')) values.note = 'Stripe · 智能识别';

  const summary = matchedFields.length > 0
    ? `已智能识别并回填：${matchedFields.join('、')}`
    : '未识别到邮箱、金额或订单号，请粘贴包含付款金额或邮箱的完整通知文本。';

  return { matchedFields, values, summary };
}

function fmtDateShort(ts?: number | null): string {
  if (!ts) return '永久有效';
  try {
    return new Date(ts * 1000).toISOString().slice(0, 10);
  } catch {
    return String(ts);
  }
}

export function buildRenewalReminderMessage(record: IssuedLicenseRecord, remainingDays: number | undefined, lang: 'zh' | 'en'): string {
  const tierName = record.tier === 'lab'
    ? 'ToFu Studio Research Lab'
    : record.tier === 'enterprise'
      ? 'ToFu Studio Enterprise'
      : 'ToFu Studio Pro';
  const name = record.display_name || '';
  if (lang === 'en') {
    return [
      `Hi${name ? ` ${name}` : ''},`,
      '',
      `A quick heads-up that your ${tierName} license (${record.license_id}) ${remainingDays != null ? `has ${remainingDays} day(s) remaining and ` : ''}expires on ${fmtDateShort(record.expires_at)}.`,
      '',
      'When you renew, any remaining days are automatically carried over onto your new signed offline license — zero downtime and all your local projects stay untouched.',
      '',
      'Just reply to this message whenever you are ready to renew or adjust seats!',
    ].join('\n');
  }
  return [
    `${name ? `${name} 你好：` : '你好：'}`,
    '',
    `贴心提醒一下，你的 ${tierName} 授权（证书号 ${record.license_id}）${remainingDays != null ? `还有 ${remainingDays} 天` : ''}将于 ${fmtDateShort(record.expires_at)} 到期。`,
    '',
    '提前续期的话，剩余有效期会自动无缝顺延到新授权码上，不会中断使用，本地所有数据与配置完全保留。',
    '',
    '如需续费或调整席位数，直接回复我就好！',
  ].join('\n');
}

export function buildTrialConversionMessage(record: IssuedLicenseRecord, remainingDays: number | undefined): string {
  const name = record.display_name || '';
  const tierName = record.tier === 'lab' ? '高校课题组版 (Research Lab)' : 'ToFu Studio Pro';
  return [
    `${name ? `${name} 你好：` : '你好：'}`,
    '',
    `看到你的 ${tierName} 试用授权（${record.seats} 席${remainingDays != null ? `，剩余 ${remainingDays} 天` : ''}）正在体验中，想顺便回访一下：`,
    '1. 团队成员安装和日常跑实验/写作还顺手吗？有没有遇到任何卡点需要我远程协助？',
    '2. 如果准备转为正式年包，我们支持直接微信/支付宝或课题组对公报销开票，转正后无缝沿用现有数据，无需重装。',
    '',
    '有任何功能建议或采购流程需要配合（报价单/合同/发票），随时告诉我！',
  ].join('\n');
}

export interface DecodedTokenPayload {
  schema?: string;
  license_id?: string;
  issuer?: string;
  subject?: {
    owner_user_id?: string;
    tenant_id?: string | null;
    display_name?: string | null;
    billing_email?: string | null;
  };
  tier?: string;
  seats?: number;
  max_devices?: number | null;
  issued_at?: number;
  expires_at?: number | null;
  grace_until?: number | null;
  order_ref?: string | null;
}

export interface DecodedTokenReport {
  validFormat: boolean;
  error?: string;
  payload?: DecodedTokenPayload;
  signaturePreview?: string;
  matchedRecord?: IssuedLicenseRecord;
  isRevokedInHost: boolean;
  isExpired: boolean;
  remainingDays: number | null;
  statusTone: 'ok' | 'warn' | 'danger' | 'muted';
  statusBadge: string;
  statusSummary: string;
}

function decodeBase64UrlUtf8(b64url: string): string {
  const padded = b64url.replace(/-/g, '+').replace(/_/g, '/') + '='.repeat((4 - (b64url.length % 4)) % 4);
  const bin = atob(padded);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i += 1) bytes[i] = bin.charCodeAt(i);
  return new TextDecoder().decode(bytes);
}

export function decodeLicenseToken(rawToken: string, overview: AdminOverview | null): DecodedTokenReport {
  const trimmed = rawToken.trim();
  if (!trimmed) {
    return {
      validFormat: false,
      error: '请粘贴以 tofu.license.v1. 开头的离线授权码。',
      isRevokedInHost: false,
      isExpired: false,
      remainingDays: null,
      statusTone: 'muted',
      statusBadge: '等待输入',
      statusSummary: '粘贴客户发来的授权码，即可秒解权限信息并自动比对本机签发台账与吊销列表。',
    };
  }

  const parts = trimmed.split('.');
  if (parts.length !== 5 || parts[0] !== 'tofu' || parts[1] !== 'license' || parts[2] !== 'v1' || !parts[3] || !parts[4]) {
    return {
      validFormat: false,
      error: '格式不符合 tofu.license.v1.<payload>.<signature> 标准结构，请检查是否粘贴完整或包含多余换行。',
      isRevokedInHost: false,
      isExpired: false,
      remainingDays: null,
      statusTone: 'danger',
      statusBadge: '格式无效',
      statusSummary: '不是合法的 ToFu 离线授权码格式。',
    };
  }

  let payload: DecodedTokenPayload;
  try {
    const jsonText = decodeBase64UrlUtf8(parts[3]);
    const parsed: unknown = JSON.parse(jsonText);
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      throw new Error('payload is not an object');
    }
    payload = parsed as DecodedTokenPayload;
  } catch {
    return {
      validFormat: false,
      error: '载荷 Base64URL 解码或 JSON 解析失败，授权码可能已被截断或篡改。',
      isRevokedInHost: false,
      isExpired: false,
      remainingDays: null,
      statusTone: 'danger',
      statusBadge: '载荷损坏',
      statusSummary: '无法解析授权载荷内容。',
    };
  }

  const now = overview?.as_of ?? Math.floor(Date.now() / 1000);
  const licenseId = payload.license_id ?? '';
  const matchedRecord = overview?.issued.find(r => r.token === trimmed || (licenseId && r.license_id === licenseId));
  const isRevokedInHost = Boolean(
    matchedRecord?.revoked
    || matchedRecord?.refunded_at
    || (licenseId && overview?.revoked_ids.includes(licenseId)),
  );
  const isExpired = payload.expires_at != null && now >= payload.expires_at;
  const remainingDays = payload.expires_at != null && !isExpired
    ? Math.ceil((payload.expires_at - now) / 86400)
    : null;

  const signaturePreview = parts[4].length > 20
    ? `${parts[4].slice(0, 12)}…${parts[4].slice(-8)}`
    : parts[4];

  let statusTone: DecodedTokenReport['statusTone'] = 'ok';
  let statusBadge = '台账匹配 · 有效';
  let statusSummary = '该授权码与本机签发台账完全吻合，且未被吊销。';

  if (isRevokedInHost) {
    statusTone = 'danger';
    statusBadge = matchedRecord?.refunded_at ? '已退款并永久吊销' : '已在吊销列表中';
    statusSummary = '此证书已被本机标记吊销。离线客户端需同步吊销列表以使其失效。';
  } else if (isExpired) {
    statusTone = 'warn';
    statusBadge = '已过有效期';
    statusSummary = `授权已于 ${fmtDateShort(payload.expires_at)} 到期。可在台账中为其发起续期。`;
  } else if (!matchedRecord) {
    statusTone = 'warn';
    statusBadge = '未在本机台账登记';
    statusSummary = '格式可解码，但未在本机已签发台账中找到匹配记录（可能是旧备份、其他签发机签发或伪造载荷；客户端将以内置 Ed25519 公钥做最终密码学验签）。';
  } else if (matchedRecord.token !== trimmed) {
    statusTone = 'danger';
    statusBadge = '签名与台账存档不一致';
    statusSummary = '证书号匹配，但完整 Token 字符串与台账留存不一致，请警惕伪造或复制错误。';
  } else if (remainingDays != null && remainingDays <= 30) {
    statusTone = 'warn';
    statusBadge = `有效 · 即将到期 (剩 ${remainingDays} 天)`;
    statusSummary = '授权在有效期内，但距离到期不足 30 天，建议提前发送续费提醒。';
  }

  return {
    validFormat: true,
    payload,
    signaturePreview,
    matchedRecord,
    isRevokedInHost,
    isExpired,
    remainingDays,
    statusTone,
    statusBadge,
    statusSummary,
  };
}
