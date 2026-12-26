// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import {
  buildCsvExport,
  buildSalesCsv,
  buildCustomerDeliveryMessage,
  mountStudioAdminConsole,
  type AdminOverview,
  type IssuedLicenseRecord,
  type StudioConsolePorts,
} from './studio-console';
import { subscriptionLedger } from './subscriptions';
import {
  buildCustomerProfiles,
  buildSmartInsights,
  decodeLicenseToken,
  parseSmartOrderText,
} from './analytics';

function sampleRecord(revoked = false): IssuedLicenseRecord {
  return {
    license_id: 'lic_pro_1',
    key_id: 'abcd1234',
    tier: 'pro',
    owner_user_id: 'alice',
    display_name: 'Alice',
    billing_email: 'alice@uni.edu',
    seats: 1,
    max_devices: 5,
    issued_at: 1_700_000_000,
    expires_at: 1_731_536_000,
    order_ref: 'AFD-001',
    note: 'Early bird',
    token: 'tofu.license.v1.eyJ0ZXN0IjoxfQ.c2ln',
    revoked,
  };
}

function sampleOverview(withKey: boolean, issued: IssuedLicenseRecord[] = []): AdminOverview {
  return {
    afdian_configured: true,
    preflight: {auth_mode:"private",issuer: withKey ? "ready" : "missing", merchant_configured:true,sku_configured:true,
      expected_verification:withKey ? "embedded/" + "a".repeat(64) : null},
    issuer: withKey
      ? { key_id: 'abcd1234', public_key_b64: 'PUBKEY_B64', created_at: 1_700_000_000 }
      : null,
    trusted_public_keys: withKey ? ['PUBKEY_B64'] : [],
    revoked_ids: issued.filter(i => i.revoked).map(i => i.license_id),
    stats: {
      total_issued: issued.length,
      active_pro: issued.filter(i => !i.revoked && i.tier === 'pro').length,
      active_lab: issued.filter(i => !i.revoked && i.tier === 'lab').length,
      active_enterprise: 0,
      revoked_count: issued.filter(i => i.revoked).length,
      estimated_arr_usd: issued.filter(i => !i.revoked).length * 199,
      estimated_arr_cny: issued.filter(i => !i.revoked).length * 799,
    },
    issued,
  };
}

describe('studio commercial admin console', () => {
  it('initializes Ed25519 key, mints a license, revokes it, and switches to deploy checklist', async () => {
    const root = document.createElement('div');
    document.body.append(root);

    let currentOverview = sampleOverview(false, []);
    const ports: StudioConsolePorts = {
      fulfill: vi.fn(),
      overview: vi.fn(async () => currentOverview),
      initKey: vi.fn(async () => {
        currentOverview = sampleOverview(true, []);
        return currentOverview.issuer!;
      }),
      mint: vi.fn(async () => {
        const rec = sampleRecord(false);
        currentOverview = sampleOverview(true, [rec]);
        return { key_id: 'abcd1234', public_key_b64: 'PUBKEY_B64', minted: [rec] };
      }),
      revoke: vi.fn(async () => {
        currentOverview = sampleOverview(true, [sampleRecord(true)]);
        return currentOverview;
      }),
      unrevoke: vi.fn(async () => {
        currentOverview = sampleOverview(true, [sampleRecord(false)]);
        return currentOverview;
      }),
    };

    const ctrl = mountStudioAdminConsole(root, ports);
    expect(await ctrl.refresh()).toBe(true);

    // 1. Initialize signing key
    root.querySelector<HTMLButtonElement>('[data-studio-init-key]')?.click();
    await vi.waitFor(() => {
      expect(ports.initKey).toHaveBeenCalledTimes(1);
      expect(root.textContent).toContain('TOFU_DISTRIBUTION_PUBLIC_KEYS=PUBKEY_B64');
    });

    // 2. Mint Pro license
    root.querySelector<HTMLButtonElement>('[data-studio-mint-submit]')?.click();
    await vi.waitFor(() => {
      expect(ports.mint).toHaveBeenCalledTimes(1);
      expect(root.querySelector('.sc-token-preview')).not.toBeNull();
    });

    // 3. Revoke license in 1 click
    root.querySelector<HTMLButtonElement>('[data-studio-revoke-id="lic_pro_1"]')?.click();
    await vi.waitFor(() => {
      expect(ports.revoke).toHaveBeenCalledWith('lic_pro_1');
      expect(root.textContent).toContain('已吊销');
    });

    // 4. Switch to deploy hub tab
    root.querySelector<HTMLButtonElement>('[data-studio-subtab="deploy"]')?.click();
    expect(root.textContent).toContain('docker-compose.commercial.yml');
    expect(root.textContent).toContain('TOFU_DISTRIBUTION_PUBLIC_KEYS');
    expect(root.textContent).not.toContain('发出 3 份');

    root.remove();
  });

  it('quick-fills WeChat/MoR/Lab orders in one click and exposes raw GitHub public key copy', async () => {
    const root = document.createElement('div');
    document.body.replaceChildren(root);
    const mint = vi.fn(async () => ({ key_id: 'abcd1234', public_key_b64: 'PUBKEY_B64', minted: [sampleRecord()] }));
    const ctrl = mountStudioAdminConsole(root, {
      overview: vi.fn(async () => sampleOverview(true)),
      initKey: vi.fn(),
      mint,
      fulfill: vi.fn(),
      revoke: vi.fn(),
      unrevoke: vi.fn(),
    });
    await ctrl.refresh();

    expect(root.querySelector('[data-copy-raw-pubkey]')).not.toBeNull();
    expect(root.querySelector('[data-copy-var-name]')).not.toBeNull();

    root.querySelector<HTMLButtonElement>('[data-quick-order="wx_early"]')?.click();
    expect(root.querySelector<HTMLSelectElement>('[name="currency"]')?.value).toBe('CNY');
    expect(root.querySelector<HTMLInputElement>('[name="amount"]')?.value).toBe('199.00');
    expect(root.querySelector<HTMLInputElement>('[name="order_ref"]')?.value).toMatch(/^WX-/);

    root.querySelector<HTMLButtonElement>('[data-quick-order="mor_early"]')?.click();
    expect(root.querySelector<HTMLSelectElement>('[name="currency"]')?.value).toBe('USD');
    expect(root.querySelector<HTMLInputElement>('[name="amount"]')?.value).toBe('99.00');
    expect(root.querySelector<HTMLInputElement>('[name="order_ref"]')?.value).toMatch(/^MOR-/);

    root.querySelector<HTMLButtonElement>('[data-quick-order="lab_trial"]')?.click();
    expect(root.querySelector<HTMLSelectElement>('[name="tier"]')?.value).toBe('lab');
    expect(root.querySelector<HTMLInputElement>('[name="days"]')?.value).toBe('14');
    expect(root.querySelector<HTMLSelectElement>('[name="currency"]')?.value).toBe('');

    root.remove();
  });

  it('authenticates inline before switching open mode to private and unlocks in place without redirecting', async () => {
    const { ApiError } = await import('../api/transport');
    const root = document.createElement('div');
    document.body.replaceChildren(root);
    const login = vi.fn(async () => ({ ok: true }));
    const setAuthMode = vi.fn(async () => ({ mode: 'private' as const }));
    const navigate = vi.fn();
    const overview = vi.fn()
      .mockRejectedValueOnce(new ApiError('forbidden', { status: 403, code: 'license_private_issuer_required' }))
      .mockResolvedValueOnce(sampleOverview(true));
    const ctrl = mountStudioAdminConsole(root, {
      overview,
      initKey: vi.fn(),
      mint: vi.fn(),
      fulfill: vi.fn(),
      revoke: vi.fn(),
      unrevoke: vi.fn(),
      authMode: vi.fn(async () => ({
        mode: 'open',
        env_locked: false,
        owner_email: 'owner@example.com',
        owner_password_configured: true,
      })),
      login,
      setAuthMode,
      setOwnerCredentials: vi.fn(),
      navigate,
    });

    await ctrl.refresh();
    await vi.waitFor(() => expect(root.querySelector('[data-studio-inline-login]')).not.toBeNull());
    expect(root.querySelector<HTMLInputElement>('[name="login_email"]')?.value).toBe('owner@example.com');

    root.querySelector<HTMLInputElement>('[name="login_password"]')!.value = 'secret-pass-123';
    root.querySelector<HTMLButtonElement>('[data-studio-inline-login]')!.click();
    await vi.waitFor(() => {
      expect(login).toHaveBeenCalledWith({ email: 'owner@example.com', password: 'secret-pass-123' });
      expect(setAuthMode).toHaveBeenCalledWith('private');
      expect(root.querySelector('[data-studio-mint-submit]')).not.toBeNull();
    });
    expect(navigate).not.toHaveBeenCalled();
    root.remove();
  });

  it('formats bilingual delivery scripts and valid CSV export', () => {
    const rec = sampleRecord(false);
    expect(buildCustomerDeliveryMessage(rec, 'zh')).toContain(rec.token);
    expect(buildCustomerDeliveryMessage(rec, 'en')).toContain(rec.token);
    const csv = buildCsvExport([rec]);
    expect(csv).toContain('license_id,tier,seats');
    expect(csv).toContain('lic_pro_1');
  });
});

describe('merchant fulfillment', () => {
  async function form() {
    const root = document.createElement('div');
    document.body.replaceChildren(root);
    const mint = vi.fn().mockResolvedValue({ minted: [sampleRecord()] });
    const overview = vi.fn(async () => sampleOverview(true));
    const ctrl = mountStudioAdminConsole(root, { overview, mint, fulfill: vi.fn(), initKey: vi.fn(), revoke: vi.fn(), unrevoke: vi.fn() });
    await ctrl.refresh();
    return { root, mint, overview, ctrl };
  }

  it('sends only an order number for Afdian, never browser-selected entitlements', async () => {
    const { root, mint } = await form();
    root.querySelector<HTMLInputElement>('[name="afdian_order"]')!.value = '20261217999999999999';
    root.querySelector<HTMLButtonElement>('[data-verify-afdian]')!.click();
    await vi.waitFor(() => expect(mint).toHaveBeenCalledWith({ afdian_order: '20261217999999999999' }));
  });

  it('records exact minor units, retains failed entries and keeps delivery separate from refresh', async () => {
    const { root, mint, overview } = await form();
    const input = (name: string) => root.querySelector<HTMLInputElement>(`[name="${name}"]`)!;
    const submit = () => root.querySelector<HTMLButtonElement>('[data-studio-mint-submit]')!.click();
    input('order_ref').value = 'PO-1';
    input('currency').value = 'CNY';
    input('amount').value = '199.09';
    input('cost').value = '0.29';
    mint.mockRejectedValueOnce(new Error('offline'));
    submit();
    await vi.waitFor(() => expect(root.textContent).toContain('offline'));
    expect(input('order_ref').value).toBe('PO-1');
    expect(mint).toHaveBeenCalledWith(expect.objectContaining({
      payment: { currency: 'CNY', amount_minor: 19909, cost_minor: 29 },
    }));
    overview.mockRejectedValueOnce(new Error('stale'));
    submit();
    await vi.waitFor(() => expect(root.querySelector('.sc-token-preview')).not.toBeNull());
    expect(root.textContent).toContain('已签发');
    expect(root.textContent).toContain('刷新');
  });

  it('exports reconciliation data without customer contact, activation keys or unpaid inventory', () => {
    const csv = buildSalesCsv([sampleRecord(), {
      ...sampleRecord(), order_ref: '=1+2', payment_source: 'manual',
      payment: { currency: 'CNY', amount_minor: 19900 },
    }]);
    expect(csv.split('\n')).toHaveLength(2);
    expect(csv).toContain("'=1+2");
    expect(csv).toContain('19900');
    expect(csv).not.toContain('tofu.license');
    expect(csv).not.toContain('alice@');
  });

  it('separates gross by currency and excludes unpriced inventory from sales', async () => {
    const { root, overview, ctrl } = await form();
    overview.mockResolvedValue(sampleOverview(true, [
      sampleRecord(),
      { ...sampleRecord(), payment: { currency: 'CNY', amount_minor: 19900, cost_minor: 900 } },
      { ...sampleRecord(true), payment: { currency: 'USD', amount_minor: 9900 } },
    ]));
    await ctrl.refresh();
    const kpis = root.querySelector('.sc-kpi-grid')!.textContent;
    expect(kpis).toContain('¥199.00');
    expect(kpis).toContain('¥190.00');
    expect(kpis).toContain('3 / 1');
    expect(kpis).toContain('$99.00');
    expect(kpis).not.toContain('ARR');
  });
});

describe('subscription operations', () => {
  const paid: IssuedLicenseRecord = {
    ...sampleRecord(), payment: {currency: 'CNY',amount_minor:19900}, payment_source:'afdian',
  };
  async function ops(issued: IssuedLicenseRecord[]) {
    const root = document.createElement('div');
    document.body.replaceChildren(root);
    const overview = vi.fn(async () => ({...sampleOverview(true, issued),as_of: 1_700_000_100}));
    const mint = vi.fn(async () => ({minted: [paid], key_id:'kid',public_key_b64:'pub'}));
    const fulfill = vi.fn(async (_id: string, action: 'delivered'|'refunded') =>
      ({...sampleOverview(true, [{...paid,delivered_at: 1_700_000_110,
        ...(action === 'refunded' ? {refunded_at:1_700_000_120,revoked:true}: {})}]),as_of:1_700_000_120}));
    const ctrl = mountStudioAdminConsole(root, { overview, mint, fulfill, initKey:vi.fn(), revoke:vi.fn(), unrevoke:vi.fn() });
    await ctrl.refresh();
    const click=(selector:string)=>root.querySelector<HTMLButtonElement>(selector)!.click();
    ctrl.openOrders();
    expect(root.querySelector('[data-studio-subtab="orders"]')?.getAttribute('data-active')).toBe('true');
    return {root,click,fulfill,mint};
  }

  it('keeps delivery separate from copying and requires confirmation for a settled refund',async()=>{
    const {root, click, fulfill}=await ops([paid]);
    expect(root.textContent).toContain('待发货');
    expect(root.textContent).toContain('剩余 365 天');
    expect(root.querySelector('tbody tr td:first-child strong')?.textContent).toBe(paid.order_ref);
    expect(root.querySelector('tbody details')?.textContent).toContain(paid.license_id);
    expect(fulfill).not.toHaveBeenCalled();
    click('[data-order-action="delivered"]');
    expect(fulfill).not.toHaveBeenCalled();
    click('[data-confirm-order]');
    await vi.waitFor(()=>expect(root.querySelector('[data-order-action="delivered"]')).toBeNull());
    expect(fulfill).toHaveBeenCalledWith('lic_pro_1','delivered');
    expect(root.textContent).toContain('已交付');
    click('[data-order-action="refunded"]');
    expect(root.textContent).toContain('不会划款');
    expect(root.querySelector('.sc-notice--ok')).toBeNull();
    click('[data-confirm-order]');
    await vi.waitFor(()=>expect(root.querySelector('[data-order-action="refunded"]')).toBeNull());
    expect(root.textContent).toContain('已退款');
    expect(root.querySelector('[data-studio-revoke-id]')).toBeNull();
    expect(root.querySelector('[data-order-renew]')).toBeNull();
    expect(root.querySelector('tbody')?.textContent).not.toContain('复制码');
  });

  it('renews an expired order only against a new verified payment',async()=>{
    const {root, click, mint}=await ops([{...paid,expires_at:1_700_000_010}]);
    expect(root.textContent).toContain('已过期');
    click('[data-order-renew]');
    root.querySelector<HTMLInputElement>('[name="afdian_order"]')!.value='22222222';
    click('[data-verify-afdian]');
    await vi.waitFor(()=>expect(mint).toHaveBeenCalledWith({afdian_order:'22222222',renew_license_id:paid.license_id}));
  });

  it('surfaces all undelivered orders and excludes refunded or superseded licenses',async()=>{
    const {root,click}=await ops([...Array.from({length:52},(_,i)=>({...paid,license_id:'order'+i})),
      {...paid, license_id:'order53',renewed_from:'order51'},
      {...paid, license_id:'order54',refunded_at:1_700_000_020,revoked:true}]);
    click('[data-order-filter="pending"]');
    expect(root.querySelectorAll('[data-order-action="delivered"]')).toHaveLength(52);
    expect(root.querySelector('tbody')?.textContent).toContain('order53');
    expect(root.querySelector('tbody')?.textContent).not.toContain('order54');
  });

  it('treats only non-revoked, non-refunded renewals as blocking predecessors', () => {
    const base: IssuedLicenseRecord = {
      ...paid,
      license_id: 'lic_prev',
      revoked: false,
      refunded_at: null,
      renewed_from: null,
    };
    const stateFor = (successor: Partial<IssuedLicenseRecord>) => {
      const ledger = subscriptionLedger({
        ...sampleOverview(true, [
          base,
          { ...paid, license_id: 'lic_unrelated', order_ref: 'AFD-UNREL' },
          {
            ...paid,
            license_id: 'lic_next',
            order_ref: 'AFD-002',
            renewed_from: base.license_id,
            revoked: false,
            refunded_at: null,
            ...successor,
          },
        ]),
        as_of: 1_700_000_100,
      });
      return ledger.rows.find(row => row.record.license_id === base.license_id)!.state;
    };

    const withActive = stateFor({ revoked: false, refunded_at: null });
    expect(withActive.canRefund).toBe(false);
    expect(withActive.canRenew).toBe(false);
    expect(withActive.active).toBe(false);
    expect(withActive.status).toBe('已续期');

    const withRevoked = stateFor({ revoked: true, refunded_at: null });
    expect(withRevoked.canRefund).toBe(true);
    expect(withRevoked.canRenew).toBe(true);
    expect(withRevoked.active).toBe(true);
    expect(withRevoked.status).toBe('生效中');

    const withRefunded = stateFor({ revoked: false, refunded_at: 1_700_000_050 });
    expect(withRefunded.canRefund).toBe(true);
    expect(withRefunded.canRenew).toBe(true);
    expect(withRefunded.active).toBe(true);
    expect(withRefunded.status).toBe('生效中');
  });
});

describe('商家开售检查', () => {
  const ready = {
    auth_mode:'private', issuer:'ready', merchant_configured:true, sku_configured:true,
    expected_verification: 'embedded/' + 'a'.repeat(64),
  } as const;
  function setup() {
    const root = document.createElement('section');
    document.body.replaceChildren(root);
    const ports = {
      overview: vi.fn(async ():Promise<AdminOverview> => ({
        ...sampleOverview(true,[sampleRecord()]), preflight: ready, afdian_configured:true,
      })),
      initKey:vi.fn(), mint:vi.fn(), fulfill:vi.fn(), revoke:vi.fn(), unrevoke:vi.fn(),
    };
    return {root,ports,ctrl:mountStudioAdminConsole(root,ports)};
  }
  it('allows signing directly in personal open mode without forcing private login', async () => {
    const root = document.createElement('div');
    document.body.replaceChildren(root);
    const openOverview: AdminOverview = {
      ...sampleOverview(true),
      preflight: {
        auth_mode: 'open',
        issuer: 'ready',
        expected_verification: `embedded/${'a'.repeat(64)}`,
        merchant_configured: true,
        sku_configured: true,
      },
    };
    const mint = vi.fn().mockResolvedValue({ minted: [sampleRecord()] });
    const ctrl = mountStudioAdminConsole(root, {
      overview: vi.fn(async () => openOverview),
      initKey: vi.fn(),
      mint,
      fulfill: vi.fn(),
      revoke: vi.fn(),
      unrevoke: vi.fn(),
    });
    await ctrl.refresh();
    expect(root.textContent).toContain('本地开放 · 正常');
    expect(root.querySelector('[data-studio-mint-submit]')).not.toBeNull();
    root.remove();
  });

  it('clears stale orders and offers remediation when issuer access is denied',async()=>{
    const {ApiError} = await import('../api/transport');
    const {root,ports,ctrl}=setup();
    await ctrl.refresh();
    ctrl.openOrders();
    expect(root.textContent).toContain('AFD-001');
    ports.overview.mockRejectedValue(new ApiError('forbidden',{status:403,code:'license_private_issuer_required'}));
    for(let i=0;i<2;i++){
      await ctrl.refresh();
      ctrl.openOrders();
      expect(root.textContent).toContain('TOFU_AUTH_MODE=private');
      expect(root.textContent).not.toContain('AFD-001');
      expect(root.querySelector('[data-studio-mint-submit]')).toBeNull();
    }
    expect(ports.initKey).not.toHaveBeenCalled();
  });
  it('never restores an expired ledger when an earlier overview arrives late', async () => {
    const { ApiError } = await import('../api/transport');
    const { root, ports, ctrl } = setup();
    await ctrl.refresh();
    ctrl.openOrders();
    expect(root.textContent).toContain('AFD-001');
    let finish!: (data: AdminOverview) => void;
    ports.overview.mockReturnValueOnce(new Promise(resolve => { finish = resolve; }));
    const oldRead = ctrl.refresh();
    ports.overview.mockRejectedValueOnce(new ApiError('expired', { status: 401 }));
    await ctrl.refresh();
    expect(root.textContent).not.toContain('AFD-001');
    finish(sampleOverview(true, [sampleRecord()]));
    await oldRead;
    ctrl.openOrders();
    expect(root.textContent).not.toContain('AFD-001');
    expect(root.textContent).toContain('重新使用管理员凭据登录');
    expect(root.querySelector('table')).toBeNull();
  });
  it('keeps a new ledger when a previous session finishes a delivery update', async () => {
    const { ApiError } = await import('../api/transport');
    const { root, ports, ctrl } = setup();
    const paid = { ...sampleRecord(), payment: { currency: 'CNY' as const, amount_minor: 19900 } };
    const previous = { ...sampleOverview(true, [paid]), as_of: paid.issued_at + 1 };
    ports.overview.mockResolvedValueOnce(previous);
    await ctrl.refresh();
    ctrl.openOrders();
    let deliver!: (data: AdminOverview) => void;
    const pending = new Promise<AdminOverview>(resolve => { deliver = resolve; });
    ports.fulfill.mockReturnValueOnce(pending);
    root.querySelector<HTMLButtonElement>('[data-order-action=delivered]')!.click();
    root.querySelector<HTMLButtonElement>('[data-confirm-order]')!.click();
    expect(ports.fulfill).toHaveBeenCalledTimes(1);
    ports.overview.mockRejectedValueOnce(new ApiError('forbidden', { status: 403 }));
    await ctrl.refresh();
    expect(root.querySelector('table')).toBeNull();
    ports.overview.mockResolvedValueOnce(sampleOverview(true, [{ ...paid, order_ref: 'NEW-002' }]));
    await ctrl.refresh();
    expect(root.textContent).toContain('NEW-002');
    deliver(previous);
    await pending;
    expect(root.textContent).toContain('NEW-002');
    expect(root.textContent).not.toContain('AFD-001');
    expect(root.textContent).not.toContain('已记录交付时间');
    expect(ports.fulfill).toHaveBeenCalledTimes(1);
  });
  it('drops a late simulated issue result without fetching the expired ledger again', async () => {
    const { root, ports, ctrl } = setup();
    await ctrl.refresh();
    let complete!: () => void;
    const pending = new Promise<{ minted: IssuedLicenseRecord[] }>(resolve => {
      complete = () => resolve({ minted: [sampleRecord()] });
    });
    ports.mint.mockReturnValueOnce(pending);
    root.querySelector<HTMLButtonElement>('[data-studio-mint-submit]')!.click();
    expect(ports.mint).toHaveBeenCalledTimes(1);
    ctrl.expireSession();
    ctrl.expireSession();
    expect(root.querySelector('[data-studio-mint-submit]')).toBeNull();
    expect(root.querySelector<HTMLButtonElement>('button')?.disabled).toBe(false);
    complete();
    await pending;
    expect(ports.overview).toHaveBeenCalledTimes(1);
    expect(root.querySelector('.sc-token-preview')).toBeNull();
    expect(root.textContent).toContain('重新使用管理员凭据登录');
  });
  it('ignores an old denial after a new authorized overview has loaded', async () => {
    const { ApiError } = await import('../api/transport');
    const { root, ports, ctrl } = setup();
    let rejectOld!: (error: Error) => void;
    ports.overview.mockReturnValueOnce(new Promise((_, reject) => { rejectOld = reject; }));
    const oldRead = ctrl.refresh();
    ctrl.expireSession();
    await ctrl.refresh();
    ctrl.openOrders();
    rejectOld(new ApiError('expired', { status: 401 }));
    await oldRead;
    expect(root.textContent).toContain('AFD-001');
    expect(root.textContent).not.toContain('访问已失效');
  });
  it('hides the ledger if an older server returns no private-mode result',async()=>{
    const {root,ports,ctrl}=setup();
    ports.overview.mockResolvedValue({...sampleOverview(true,[sampleRecord()]),preflight:undefined});
    await ctrl.refresh();
    ctrl.openOrders();
    expect(root.textContent).not.toContain('AFD-001');
    expect(root.textContent).toContain('更新签发服务');
    expect(root.querySelector('table')).toBeNull();
  });
  it('suspends a stale form when the key registry changes during submission',async()=>{
    const {ApiError} = await import('../api/transport');
    const {root,ports,ctrl}=setup();
    await ctrl.refresh();
    ports.mint.mockRejectedValue(new ApiError('mismatch',{status:409,code:'issuer_key_mismatch'}));
    root.querySelector<HTMLButtonElement>('[data-studio-mint-submit]')!.click();
    await vi.waitFor(()=>expect(root.textContent).toContain('签发身份与验签公钥不一致'));
    expect(root.querySelector('[data-studio-mint-submit]')).toBeNull();
    expect(ports.mint).toHaveBeenCalledTimes(1);
    await ctrl.refresh();
    expect(root.querySelector<HTMLButtonElement>('[data-studio-mint-submit]')?.disabled).toBe(false);
  });
  it('separates offline public key integrity from Afdian readiness and rechecks',async()=>{
    const {root,ports,ctrl}=setup();
    ports.overview.mockResolvedValueOnce({...sampleOverview(true), afdian_configured:false,
      preflight:{...ready,sku_configured:false}});
    await ctrl.refresh();
    expect(root.textContent).toContain('sku_detail[0].sku_id');
    expect(root.querySelector<HTMLButtonElement>('[data-verify-afdian]')?.disabled).toBe(true);
    expect(root.querySelector<HTMLButtonElement>('[data-studio-mint-submit]')?.disabled).toBe(false);
    ports.overview.mockResolvedValueOnce({...sampleOverview(true),afdian_configured:true,
      preflight:{...ready,issuer:'untrusted',expected_verification:null}});
    await ctrl.refresh();
    expect(root.textContent).toContain('public_keys.json');
    for(const selector of ['[data-studio-mint-submit]','[data-verify-afdian]']){
      expect(root.querySelector<HTMLButtonElement>(selector)?.disabled).toBe(true);
    }
    expect(root.textContent).not.toContain('TOFU_DISTRIBUTION_PUBLIC_KEYS=PUBKEY_B64');
    expect(ports.mint).not.toHaveBeenCalled();
  });
  it('requires explicit confirmation before rotation and discards stale build settings after a lost reply',async()=>{
    const {root,ports,ctrl}=setup();
    await ctrl.refresh();
    const button = (label:string)=>Array.from(root.querySelectorAll('button')).find(el=>el.textContent===label)!;
    button('安全轮换密钥').click();
    expect(ports.initKey).not.toHaveBeenCalled();
    button('取消轮换').click();
    expect(ports.initKey).not.toHaveBeenCalled();
    button('安全轮换密钥').click();
    ports.initKey.mockRejectedValue(new Error('offline'));
    button('已备份，确认轮换').click();
    await vi.waitFor(()=>expect(root.textContent).toContain('请重新检查'));
    expect(ports.initKey).toHaveBeenCalledExactlyOnceWith(true);
    expect(root.textContent).not.toContain('TOFU_DISTRIBUTION_PUBLIC_KEYS=PUBKEY_B64');
    expect(root.querySelector<HTMLButtonElement>('[data-studio-mint-submit]')?.disabled).toBe(true);
  });
  it('only accepts the exact embedded fingerprint and clears it on recheck',async()=>{
    const {root,ctrl}=setup();
    await ctrl.refresh();
    root.querySelector<HTMLButtonElement>('[data-studio-subtab=deploy]')!.click();
    const input=root.querySelector<HTMLInputElement>('[name=distribution_verification]')!;
    for(const [probe,verdict] of [
      ['unrestricted','未固定'],['runtime/'+'a'.repeat(64),'运行时'],['embedded/'+'b'.repeat(64),'不匹配'],
      ['bad','格式'],[ready.expected_verification,'完全匹配'],
    ]){
      input.value=probe;
      input.dispatchEvent(new Event('input'));
      expect(root.querySelector('[data-verification-result]')?.textContent).toContain(verdict);
    }
    await ctrl.refresh();
    expect(root.textContent).not.toContain('完全匹配');
  });
});

describe('commercial command center intelligence', () => {
  it('parses WeChat, overseas MoR, and trial text into structured order fields', () => {
    const wx = parseSmartOrderText('微信收款 ¥199.00，付款人：张同学 zhang@tsinghua.edu.cn 订单号 WX-2026122501');
    expect(wx.values.currency).toBe('CNY');
    expect(wx.values.amount).toBe('199.00');
    expect(wx.values.billing_email).toBe('zhang@tsinghua.edu.cn');
    expect(wx.values.order_ref).toBe('WX-2026122501');
    expect(wx.values.display_name).toBe('张同学');
    expect(wx.values.presetId).toBe('pro_earlybird');

    const mor = parseSmartOrderText('Creem payment received $99 from buyer@mit.edu Order #CREEM-982311');
    expect(mor.values.currency).toBe('USD');
    expect(mor.values.amount).toBe('99.00');
    expect(mor.values.billing_email).toBe('buyer@mit.edu');
    expect(mor.values.order_ref).toBe('CREEM-982311');
    expect(mor.values.presetId).toBe('pro_earlybird');

    const trial = parseSmartOrderText('清华大学 NLP 课题组申请 14 天试用，邮箱 lab@tsinghua.edu.cn');
    expect(trial.values.presetId).toBe('lab_pilot');
    expect(trial.values.currency).toBe('');
  });

  it('clusters renewed licenses into Customer 360° profiles and surfaces smart operational insights', () => {
    const now = 1_730_000_000;
    const oldLic: IssuedLicenseRecord = {
      ...sampleRecord(false),
      license_id: 'lic_1',
      owner_user_id: 'zhang',
      display_name: '张同学',
      billing_email: 'zhang@uni.edu',
      issued_at: now - 370 * 86400,
      expires_at: now - 5 * 86400,
      order_ref: 'WX-001',
      payment: { currency: 'CNY', amount_minor: 19900 },
      delivered_at: now - 370 * 86400,
    };
    const renewedExpiring: IssuedLicenseRecord = {
      ...sampleRecord(false),
      license_id: 'lic_2',
      renewed_from: 'lic_1',
      owner_user_id: 'zhang',
      display_name: '张同学',
      billing_email: 'zhang@uni.edu',
      issued_at: now - 10 * 86400,
      expires_at: now + 12 * 86400,
      order_ref: 'WX-002',
      payment: { currency: 'CNY', amount_minor: 19900 },
      delivered_at: now - 10 * 86400,
    };
    const pendingPaid: IssuedLicenseRecord = {
      ...sampleRecord(false),
      license_id: 'lic_3',
      owner_user_id: 'bob',
      display_name: 'Bob',
      billing_email: 'bob@mit.edu',
      issued_at: now - 3600,
      expires_at: now + 365 * 86400,
      order_ref: 'MOR-100',
      payment: { currency: 'USD', amount_minor: 9900 },
    };
    const labTrial: IssuedLicenseRecord = {
      ...sampleRecord(false),
      license_id: 'lic_4',
      tier: 'lab',
      seats: 25,
      owner_user_id: 'nlp_lab',
      display_name: 'NLP 课题组',
      issued_at: now - 3 * 86400,
      expires_at: now + 11 * 86400,
      order_ref: null,
    };

    const ov: AdminOverview = {
      ...sampleOverview(true, [oldLic, renewedExpiring, pendingPaid, labTrial]),
      as_of: now,
    };

    const profiles = buildCustomerProfiles(ov);
    expect(profiles).toHaveLength(3);
    const zhang = profiles.find(p => p.email === 'zhang@uni.edu')!;
    expect(zhang.totalLicenses).toBe(2);
    expect(zhang.renewalCount).toBe(1);
    expect(zhang.cnyNetMinor).toBe(39800n);
    expect(zhang.lifecycle).toBe('expiring_soon');

    const insights = buildSmartInsights(ov);
    const ids = insights.map(i => i.id);
    expect(ids).toContain('pending_deliveries');
    expect(ids).toContain('expiring_soon');
    expect(ids).toContain('trial_conversion');
  });

  it('decodes signed offline license tokens and cross-checks local revocation & ledger', () => {
    const payload = {
      schema: 'tofu.license-payload/v1',
      license_id: 'lic_decode_1',
      issuer: 'abcd1234',
      subject: { owner_user_id: 'alice', display_name: 'Alice', billing_email: 'alice@uni.edu' },
      tier: 'lab',
      seats: 25,
      issued_at: 1_700_000_000,
      expires_at: 1_731_536_000,
    };
    const bytes = new TextEncoder().encode(JSON.stringify(payload));
    const b64url = btoa(String.fromCharCode(...bytes))
      .replace(/\+/g, '-')
      .replace(/\//g, '_')
      .replace(/=+$/, '');
    const token = `tofu.license.v1.${b64url}.FAKE_ED25519_SIGNATURE_BYTES`;
    const rec: IssuedLicenseRecord = { ...sampleRecord(false), license_id: 'lic_decode_1', tier: 'lab', seats: 25, token };
    const ov: AdminOverview = { ...sampleOverview(true, [rec]), as_of: 1_700_000_100 };

    const validReport = decodeLicenseToken(token, ov);
    expect(validReport.validFormat).toBe(true);
    expect(validReport.statusTone).toBe('ok');
    expect(validReport.matchedRecord?.license_id).toBe('lic_decode_1');

    const revokedReport = decodeLicenseToken(token, { ...ov, revoked_ids: ['lic_decode_1'] });
    expect(revokedReport.isRevokedInHost).toBe(true);
    expect(revokedReport.statusTone).toBe('danger');

    const badReport = decodeLicenseToken('not-a-valid-token', ov);
    expect(badReport.validFormat).toBe(false);
    expect(badReport.statusTone).toBe('danger');
  });

  it('supports smart paste auto-fill, customers tab, token inspector tab, and slide-over drawer in the UI', async () => {
    const root = document.createElement('div');
    document.body.replaceChildren(root);
    const rec = {
      ...sampleRecord(false),
      payment: { currency: 'CNY' as const, amount_minor: 19900 },
      order_ref: 'WX-999',
    };
    const ov = { ...sampleOverview(true, [rec]), as_of: 1_700_000_100 };
    const ctrl = mountStudioAdminConsole(root, {
      overview: vi.fn(async () => ov),
      initKey: vi.fn(),
      mint: vi.fn(),
      fulfill: vi.fn(),
      revoke: vi.fn(),
      unrevoke: vi.fn(),
    });
    await ctrl.refresh();

    // 1. Smart paste auto-fill
    const pasteInput = root.querySelector<HTMLInputElement>('[data-smart-paste-input]')!;
    pasteInput.value = '微信收款 ¥199 客户：李老师 li@pku.edu.cn 订单号 WX-20261225';
    root.querySelector<HTMLButtonElement>('[data-smart-paste-apply]')!.click();
    expect(root.querySelector<HTMLInputElement>('[name="display_name"]')?.value).toBe('李老师');
    expect(root.querySelector<HTMLInputElement>('[name="billing_email"]')?.value).toBe('li@pku.edu.cn');
    expect(root.querySelector<HTMLInputElement>('[name="order_ref"]')?.value).toBe('WX-20261225');
    expect(root.querySelector<HTMLInputElement>('[name="amount"]')?.value).toBe('199.00');

    // 2. Open order slide-over drawer
    root.querySelector<HTMLButtonElement>('[data-order-inspect="lic_pro_1"]')!.click();
    expect(root.querySelector('[data-studio-drawer]')).not.toBeNull();
    expect(root.textContent).toContain('生命周期时间轴');
    root.querySelector<HTMLButtonElement>('[data-drawer-close]')!.click();
    expect(root.querySelector('[data-studio-drawer]')).toBeNull();

    // 3. Switch to Customers 360° CRM tab
    root.querySelector<HTMLButtonElement>('[data-studio-subtab="customers"]')!.click();
    expect(root.textContent).toContain('客户 360° 档案');
    expect(root.textContent).toContain('Alice');

    // 4. Switch to Token Inspector tab
    root.querySelector<HTMLButtonElement>('[data-studio-subtab="inspector"]')!.click();
    expect(root.querySelector('[data-token-inspector-input]')).not.toBeNull();
    root.querySelector<HTMLButtonElement>('[data-inspector-fill-latest]')!.click();
    expect(root.querySelector('[data-token-inspector-report]')?.textContent).toContain('lic_pro_1');

    // 5. Escape closes slide-over drawer via document listener without focusing backdrop,
    //    and copying a public key notice preserves unsaved mint form draft inputs.
    root.querySelector<HTMLButtonElement>('[data-studio-subtab="issuer"]')!.click();
    const nameField = root.querySelector<HTMLInputElement>('[name="display_name"]')!;
    nameField.value = '未提交草稿客户';
    nameField.dispatchEvent(new Event('input', { bubbles: true }));
    root.querySelector<HTMLButtonElement>('[data-copy-var-name]')!.click();
    await Promise.resolve();
    expect(root.querySelector<HTMLInputElement>('[name="display_name"]')?.value).toBe('未提交草稿客户');

    root.querySelector<HTMLButtonElement>('[data-order-inspect="lic_pro_1"]')!.click();
    expect(root.querySelector('[data-studio-drawer]')).not.toBeNull();
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    expect(root.querySelector('[data-studio-drawer]')).toBeNull();

    ctrl.destroy();
    root.remove();
  });
});
