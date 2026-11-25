// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { RouterOwnerDelegationPorts } from './router-owner-delegation';
import type { RouterOwnerDelegationState } from '../api/router.generated';
import { delegationReceiptProjects } from './fixtures/owner-delegation-receipts';

type Scope = RouterOwnerDelegationState['grant']['scopes'][number];
const router = { conversationId: 'coordinator-router', revision: 1, availability: 'available' as const };
const delegatedScopes: Scope[] = ['restart', 'conversation_control', 'owner_settings', 'project_lifecycle',
  'project_repair', 'scheduler', 'lead_authority'];
const revoked: RouterOwnerDelegationState = {
  grant: { version: 1, owner: 1, state: 'revoked', revision: 3, coverage: 'full', scopes: delegatedScopes,
    grantee: null, grantedAt: null, grantedBy: null, assurance: null, revokedAt: 2, revokedBy: null, updatedAt: 2 },
  active: false, router, actions: [],
};
const standing: RouterOwnerDelegationState = {
  grant: { version: 1, owner: 1, state: 'granted', revision: 1, coverage: 'full', scopes: delegatedScopes,
    grantee: null, grantedAt: null, grantedBy: null, assurance: null, revokedAt: null, revokedBy: null, updatedAt: null },
  active: true, router, actions: [],
};
const used: RouterOwnerDelegationState = {
  ...standing,
  actions: [{
    id: 'od-1', owner: 1, scope: 'restart',
    requester: { kind: 'global_router', conversationId: 'coordinator-router', bindingRevision: 1, tenant: null,
      turnId: 't', attemptId: 'a' },
    reason: 'Load the new release', trigger: { kind: 'owner_message', turnId: 'o', text: '重启一下' },
    target: { kind: 'server' }, grantRevision: 1, grantedBy: null, requestedAt: 1_700_000_000,
    status: 'restarting', code: null, detail: null, updatedAt: 1_700_000_000,
  }],
};
const catalog = {
  'common.loading': '加载中…', 'rich.unknown': '未确认', 'context.loadFailed': '加载失败',
  'routerDelegation.summaryOff': '代我操作：未开启', 'routerDelegation.summaryOn': '代我操作：已开启',
  'routerDelegation.hint': '总负责人可以替你重启 Tofu', 'routerDelegation.switch': '代我操作',
  'routerDelegation.noUse': '尚未使用。',
  'routerDelegation.lastUse': '最近一次：{operation}，{status}（{time}）— {reason}',
  'routerDelegation.op.restart': '重启',
  'routerDelegation.status.accepted': '已接受', 'routerDelegation.status.refused': '已拒绝',
  'routerDelegation.op.conversation_control': '会话控制', 'routerDelegation.status.restarting': '正在重启',
  'routerDelegation.op.scheduler': '定时任务', 'routerDelegation.op.lead_authority': '负责人调度 Worker',
  'routerDelegation.op.owner_settings': '修改设置', 'routerDelegation.op.project_lifecycle': '项目创建与配置',
  'routerDelegation.op.project_repair': '项目修复',
  'routerDelegation.coversFull': '涵盖全部：{scopes}。以后新增的也包含。',
};

beforeEach(() => {
  vi.resetModules();
  localStorage.clear();
  vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, status: 200, json: async () => catalog })));
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

async function setup(read: RouterOwnerDelegationState | RouterOwnerDelegationPorts['read']) {
  vi.spyOn(console, 'warn').mockImplementation(() => {});
  const i18n = await import('../i18n');
  await i18n.ready?.();
  const { createRouterOwnerDelegation } = await import('./router-owner-delegation');
  const ports: RouterOwnerDelegationPorts = {
    read: vi.fn(typeof read === 'function' ? read : async () => read),
  };
  const entry = createRouterOwnerDelegation(ports);
  document.body.replaceChildren(entry.settings);
  await vi.waitFor(() => expect(ports.read).toHaveBeenCalled());
  await Promise.resolve();
  return {
    entry,
    ports,
    summary: entry.settings.querySelector('summary') as HTMLElement,
    scopes: entry.settings.querySelector('.router-owner-delegation-scopes') as HTMLElement,
    lastUse: entry.settings.querySelector('.router-owner-delegation-last') as HTMLElement,
    detail: entry.settings.querySelector('.router-owner-delegation-detail') as HTMLElement,
    error: entry.settings.querySelector('.router-owner-delegation-error') as HTMLElement,
  };
}

describe('Act for me (the owner standing delegation)', () => {
  it('shows the standing delegation, its full coverage and its audited use, with no switch', async () => {
    const view = await setup(used);
    await vi.waitFor(() => expect(view.summary.dataset.i18n).toBe('routerDelegation.summaryOn'));
    expect(view.entry.settings.querySelector('input')).toBeNull();
    expect(view.entry.settings.querySelector('button')).toBeNull();
    expect(view.entry.settings.querySelector('.router-owner-delegation-switch')).toBeNull();
    expect(view.scopes.hidden).toBe(false);
    expect(view.scopes.textContent).toBe(
      '涵盖全部：重启, 会话控制, 修改设置, 项目创建与配置, 项目修复, 定时任务, 负责人调度 Worker。以后新增的也包含。');
    expect(view.lastUse.textContent).toContain('Load the new release');
    expect(view.ports.read).toHaveBeenCalledTimes(1);
    view.entry.destroy();
  });

  it('never presents a pending or rejected initial read as confirmed off or empty history', async () => {
    let rejectRead!: (error: Error) => void;
    const view = await setup(() => new Promise((_resolve, reject) => { rejectRead = reject; }));
    expect(view.summary.textContent).toContain('加载中…');
    expect(view.summary.textContent).toContain('代我操作');
    expect(view.lastUse.hidden).toBe(true);
    expect(view.lastUse.textContent).toBe('');
    rejectRead(new Error('passive read unavailable'));
    await vi.waitFor(() => expect(view.error.hidden).toBe(false));
    expect(view.summary.textContent).toContain('未确认');
    expect(view.summary.dataset.i18n).not.toBe('routerDelegation.summaryOff');
    expect(view.error.textContent).toContain('加载失败');
    expect(view.error.textContent).toContain('passive read unavailable');
    expect(view.lastUse.hidden).toBe(true);
    view.entry.destroy();
  });

  it.each(delegationReceiptProjects)('withdraws stale $project evidence after a failed refresh and recovers with confirmed off/empty', async ({ standing: receipt, revoked: revokedReceipt }) => {
    const view = await setup(receipt);
    await vi.waitFor(() => expect(view.summary.dataset.i18n).toBe('routerDelegation.summaryOn'));
    expect(view.lastUse.textContent).toContain(receipt.actions[0].reason);
    vi.mocked(view.ports.read).mockRejectedValue(new Error('refresh unavailable'));
    view.entry.settings.open = true;
    view.entry.settings.dispatchEvent(new Event('toggle'));
    await vi.waitFor(() => expect(view.error.hidden).toBe(false));
    expect(view.summary.textContent).toContain('未确认');
    expect(view.lastUse.hidden).toBe(true);
    expect(view.lastUse.textContent).toBe('');
    expect(view.scopes.hidden).toBe(true);
    expect(view.entry.settings.textContent).not.toContain(receipt.actions[0].reason);
    window.dispatchEvent(new Event('tofu:language-change'));
    expect(view.summary.textContent).toContain('未确认');
    vi.mocked(view.ports.read).mockResolvedValue(revokedReceipt);
    view.entry.settings.dispatchEvent(new Event('toggle'));
    await vi.waitFor(() => expect(view.summary.dataset.i18n).toBe('routerDelegation.summaryOff'));
    expect(view.error.hidden).toBe(true);
    expect(view.lastUse.hidden).toBe(false);
    expect(view.lastUse.textContent).toContain(revokedReceipt.actions[0].reason);
    view.entry.destroy();
  });

  it.each(delegationReceiptProjects)('renders $project standing and revoked receipts without inferring pending approval', async ({ standing: receipt, revoked: revokedReceipt }) => {
    const view = await setup(receipt);
    expect(view.summary.dataset.i18n).toBe('routerDelegation.summaryOn');
    await vi.waitFor(() => expect(view.lastUse.textContent).toContain('已接受'));
    expect(view.detail.hidden).toBe(true);
    vi.mocked(view.ports.read).mockResolvedValue(revokedReceipt);
    view.entry.settings.open = true;
    view.entry.settings.dispatchEvent(new Event('toggle'));
    await vi.waitFor(() => expect(view.summary.dataset.i18n).toBe('routerDelegation.summaryOff'));
    expect(view.lastUse.textContent).toContain('已拒绝');
    expect(view.detail.hidden).toBe(false);
    expect(view.detail.textContent).toBe(revokedReceipt.actions[0].detail);
    view.entry.destroy();
  });

  it('shows code-only evidence as text and clears old refusal detail on a fresh empty read', async () => {
    const state = structuredClone(delegationReceiptProjects[0].revoked);
    state.actions[0].detail = null;
    state.actions[0].code = '<refused>';
    const view = await setup(state);
    expect(view.detail.textContent).toBe('<refused>');
    expect(view.detail.children).toHaveLength(0);
    vi.mocked(view.ports.read).mockResolvedValue({ ...revoked, actions: [] });
    view.entry.settings.open = true;
    view.entry.settings.dispatchEvent(new Event('toggle'));
    await vi.waitFor(() => expect(view.detail.hidden).toBe(true));
    expect(view.detail.textContent).toBe('');
    view.entry.destroy();
  });

  it('rereads only when opened, never on a timer', async () => {
    const view = await setup(standing);
    await vi.waitFor(() => expect(view.ports.read).toHaveBeenCalledTimes(1));
    view.entry.settings.open = true;
    view.entry.settings.dispatchEvent(new Event('toggle'));
    await vi.waitFor(() => expect(view.ports.read).toHaveBeenCalledTimes(2));
    view.entry.destroy();
  });
});
