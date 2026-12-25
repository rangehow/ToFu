import type { AdminOverview, IssuedLicenseRecord } from './studio-console';

export type Fulfillment = 'delivered' | 'refunded';
export const filters = {
  all: '全部',
  pending: '待发货',
  expiringSoon: '即将到期',
  delivered: '已交付',
  trial: '试用/库存',
  lapsed: '到期与宽限',
  refunded: '已退款',
  revoked: '已吊销',
};
export type OrderFilter = keyof typeof filters;

export interface LedgerRowState {
  active: boolean;
  pending: boolean;
  paid: boolean;
  trial: boolean;
  expiringSoon: boolean;
  remaining: number | undefined;
  status: string;
  canRefund: boolean;
  canRenew: boolean;
  label: string;
  matches: Record<OrderFilter, boolean>;
}

export interface LedgerRow {
  record: IssuedLicenseRecord;
  state: LedgerRowState;
}

export function subscriptionLedger(data: AdminOverview) {
  const now = data.as_of ?? Math.floor(Date.now() / 1000);
  const renewed = new Set(
    data.issued.flatMap(r => !r.revoked && r.refunded_at == null && r.renewed_from != null ? [r.renewed_from] : []),
  );
  function state(r: IssuedLicenseRecord): LedgerRowState {
    const refunded = r.refunded_at != null;
    const superseded = renewed.has(r.license_id);
    const expired = r.expires_at != null && now >= r.expires_at;
    const active = !refunded && !r.revoked && !expired && !superseded;
    const paid = Boolean(r.payment && r.order_ref);
    const status = refunded ? '已退款' : r.revoked ? '已吊销' : superseded ? '已续期' :
      expired ? r.grace_until && now < r.grace_until && r.grace_until > r.expires_at! ? '宽限期' : '已过期' : '生效中';
    const pending = paid && active && !r.delivered_at;
    const remaining = active && r.expires_at ? Math.ceil((r.expires_at - now) / 86400) : undefined;
    const trial = active && !paid;
    const expiringSoon = active && paid && remaining != null && remaining <= 30;
    const canRefund = paid && !refunded && !superseded;
    return {
      active,
      pending,
      paid,
      trial,
      expiringSoon,
      remaining,
      status,
      canRefund,
      canRenew: canRefund && !r.revoked && Boolean(r.expires_at),
      label: !active ? status : pending ? '待发货' : r.delivered_at ? '已交付' : '未记收款',
      matches: {
        all: true,
        pending,
        expiringSoon,
        delivered: active && Boolean(r.delivered_at),
        trial,
        lapsed: expired && !refunded && !r.revoked && !superseded,
        refunded,
        revoked: r.revoked && !refunded,
      },
    };
  }
  const rows: LedgerRow[] = data.issued.map(record => ({ record, state: state(record) }));
  const counts = Object.fromEntries((Object.keys(filters) as OrderFilter[]).map(filter =>
    [filter, rows.filter(row => row.state.matches[filter]).length])) as Record<OrderFilter, number>;
  return { rows, counts, now };
}
