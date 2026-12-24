// @vitest-environment jsdom
import { beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import editionMarkup from '../../settings-panels/edition.html?raw';
import type { LicensingStatusResponse } from '../../api/endpoint-registry/licensing';
import { createEditionPanelController } from './edition';
import { setLanguage, t } from '../../i18n';
import english from '../../i18n/generated/en.generated.json';

function choose(id: string, value: string): HTMLSelectElement {
  const select = document.getElementById(id) as HTMLSelectElement;
  select.value = value;
  select.dispatchEvent(new Event('change', { bubbles: true }));
  return select;
}

function sampleStatus(
  tier: 'self_hosted' | 'community' | 'pro',
  hasStored = false,
): LicensingStatusResponse {
  const unrestricted = tier === 'self_hosted' || tier === 'pro';
  return {
    schema: 'tofu.commercial-entitlements/v1',
    tier,
    status: tier === 'self_hosted' ? 'self_hosted' : tier === 'pro' ? 'active' : 'community_default',
    subject: { owner_user_id: '1' },
    license_id: tier === 'pro' ? 'lic_pro_1' : null,
    key_id: tier === 'pro' ? '9f8e7d6c' : null,
    issued_at: tier === 'pro' ? 1_700_000_000 : null,
    expires_at: tier === 'pro' ? 1_900_000_000 : null,
    seats: 1,
    max_devices: tier === 'self_hosted' ? null : tier === 'pro' ? 5 : 1,
    has_stored_license: hasStored,
    trusted_keys_configured: tier === 'self_hosted' ? 0 : 1,
    commercial_enforced: tier !== 'self_hosted',
    plans: [
      { tier: 'community', priceUsdMonthly: 0, priceUsdYearly: 0, priceCnyMonthly: 0,
        priceCnyYearly: 0, maxDevices: 1, seats: 1, recommended: false },
      { tier: 'pro', priceUsdMonthly: 31, priceUsdYearly: 215, priceCnyMonthly: 139,
        priceCnyYearly: 930, maxDevices: 5, seats: 1, recommended: true },
      { tier: 'lab', priceUsdMonthly: null, priceUsdYearly: 3000, priceCnyMonthly: null,
        priceCnyYearly: 20000, maxDevices: null, seats: 25, recommended: false },
    ],
    features: {
      paper_studio_clean_export:
        unrestricted
          ? { verdict: 'allowed' }
          : {
              verdict: 'preview_only',
              preview_limit: 'First 3 pages preview',
              upgrade_tier: 'pro',
              reason: 'Upgrade to Pro',
            },
      cloud_channel_relay:
        unrestricted
          ? { verdict: 'allowed' }
          : { verdict: 'requires_upgrade', required_tier: 'pro', reason: 'Pro required' },
    },
  };
}

describe('settings/edition controller', () => {
  beforeAll(async () => {
    vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => english })));
    try { await setLanguage('en'); } finally { vi.unstubAllGlobals(); }
  });

  beforeEach(() => {
    document.body.innerHTML = editionMarkup;
  });

  it('shows separate local expiry and grace times and never calls an invalid key perpetual', async () => {
    const current = sampleStatus('pro', true);
    current.status = 'grace_period';
    current.grace_until = current.expires_at! + 86400;
    const ctrl = createEditionPanelController({status: async () => current, activate:vi.fn(), deactivate:vi.fn()}, document);
    await ctrl.refresh();
    const stats = document.getElementById('edStatsStrip')!;
    expect(stats.textContent).toContain(t('settings.editionStatExpires'));
    expect(stats.textContent).toContain(t('settings.editionGraceUntil'));
    current.status = 'malformed';
    current.expires_at = null;
    current.grace_until = null;
    await ctrl.refresh();
    expect(stats.textContent).not.toContain(t('settings.editionPerpetual'));
    ctrl.destroy();
  });

  it('renders live status, toggles currency, activates Pro offline token, and deactivates cleanly', async () => {
    const status = vi.fn(async () => sampleStatus('community', false));
    const activate = vi.fn(async () => sampleStatus('pro', true));
    const deactivate = vi.fn(async () => sampleStatus('community', false));
    const ctrl = createEditionPanelController({ status, activate, deactivate }, document);

    await ctrl.refresh();
    expect(status).toHaveBeenCalledTimes(1);
    expect(document.getElementById('edHeroCard')?.dataset.tier).toBe('community');
    expect(document.querySelectorAll('.ed-plan-card').length).toBe(3);
    expect(document.querySelectorAll('.ed-feature-row').length).toBe(2);
    expect(document.querySelector('.ed-fold[open]')).toBeNull();

    // Switch currency to USD
    choose('edCurrencyToggle', 'usd');
    expect(document.querySelector('.ed-plan-card[data-tier="pro"] .ed-plan-price')?.textContent).toBe('$31');
    expect(document.querySelector('.ed-plan-card[data-tier="pro"] .ed-plan-price-block')?.textContent).toContain('$215');

    // Paste token and activate
    const input = document.getElementById('edTokenInput') as HTMLTextAreaElement;
    input.value = 'tofu.license.v1.eyJ0ZXN0IjoxfQ.c2lnbmF0dXJl';
    input.dispatchEvent(new Event('input', { bubbles: true }));
    expect(document.getElementById('edTokenHint')?.dataset.valid).toBe('true');

    document.querySelector<HTMLButtonElement>('[data-edition-activate]')?.click();
    await vi.waitFor(() => expect(activate).toHaveBeenCalledTimes(1));
    expect(document.getElementById('edHeroCard')?.dataset.tier).toBe('pro');
    expect(document.querySelector('[data-feature="paper_studio_clean_export"] .ed-verdict')?.getAttribute('data-verdict')).toBe('allowed');

    // Deactivate back to Community
    document.querySelector<HTMLButtonElement>('[data-edition-deactivate]')?.click();
    await vi.waitFor(() => expect(deactivate).toHaveBeenCalledTimes(1));
    expect(document.getElementById('edHeroCard')?.dataset.tier).toBe('community');

    ctrl.destroy();
  });

  it('offers a private commercial inquiry and honors the department package', async () => {
    const status = sampleStatus('community');
    status.subject.owner_user_id = 'private-owner';
    const controller = createEditionPanelController({
      status: async () => status, activate: vi.fn(), deactivate: vi.fn(),
    }, document);
    await controller.refresh();
    choose('edCurrencyToggle', 'cny');
    choose('edQuoteSeats', '100');
    choose('edQuoteYears', '3');
    expect(document.querySelector('.ed-quote-total')?.textContent).toBe('¥126,990');
    const mail = document.querySelector<HTMLAnchorElement>('#edQuoteSummary a')!;
    expect(mail.href).toMatch(/^mailto:rangehow@foxmail.com/);
    expect(decodeURIComponent(mail.href)).toContain('126,990');
    expect(mail.href).not.toContain('private-owner');
    expect(document.querySelector('[data-tier="pro"] a')).not.toBeNull();
    controller.destroy();
  });

  it('leaves edition and prices unknown when the licensing status read fails', async () => {
    const controller = createEditionPanelController({
      status: vi.fn().mockRejectedValue(new Error('503')),
      activate: vi.fn(),
      deactivate: vi.fn(),
    }, document);
    await controller.refresh();
    expect(document.getElementById('edHeroCard')?.dataset.tier).toBeUndefined();
    expect(document.getElementById('edOverviewFeedback')?.textContent).toBe(t('settings.editionStatusUnavailable'));
    expect(document.querySelectorAll('.ed-plan-card')).toHaveLength(0);
    expect(document.querySelectorAll('.ed-device-row, .ed-receipt-row')).toHaveLength(0);
    controller.destroy();
  });

  it('refreshes the reopened panel through its current controller', async () => {
    const first = vi.fn(async () => sampleStatus('community'));
    const second = vi.fn(async () => sampleStatus('pro', true));
    const shared = { activate: vi.fn(), deactivate: vi.fn() };
    const before = createEditionPanelController({ ...shared, status: first }, document);
    await before.refresh();
    before.destroy();
    const after = createEditionPanelController({ ...shared, status: second }, document);
    await after.refresh();
    document.querySelector<HTMLButtonElement>('#edHeroActions button')?.click();
    await vi.waitFor(() => expect(second).toHaveBeenCalledTimes(2));
    expect(first).toHaveBeenCalledTimes(1);
    after.destroy();
  });

  it('renders deliverable ledger, enrolls/revokes workstation seats, and updates Lab quote', async () => {
    const status = vi.fn(async () => sampleStatus('pro', true));
    const activate = vi.fn(async () => sampleStatus('pro', true));
    const deactivate = vi.fn(async () => sampleStatus('community', false));
    const devices = vi.fn(async () => ({
      owner_user_id: '1',
      tier: 'pro' as const,
      max_devices: 5,
      used_devices: 1,
      remaining_devices: 4,
      devices: [
        {
          device_id: 'ws_mac_01',
          label: 'Mac Studio',
          platform: 'macOS',
          first_seen_at: 1_700_000_000,
          last_seen_at: 1_700_000_100,
        },
      ],
    }));
    const registerDevice = vi.fn(async () => ({
      owner_user_id: '1',
      tier: 'pro' as const,
      max_devices: 5,
      used_devices: 2,
      remaining_devices: 3,
      devices: [
        {
          device_id: 'ws_mac_01',
          label: 'Mac Studio',
          platform: 'macOS',
          first_seen_at: 1_700_000_000,
          last_seen_at: 1_700_000_100,
        },
        {
          device_id: 'ws_local',
          label: 'Linux · Studio',
          platform: 'Linux',
          first_seen_at: 1_700_000_200,
          last_seen_at: 1_700_000_200,
        },
      ],
    }));
    const revokeDevice = vi.fn(async () => ({
      owner_user_id: '1',
      tier: 'pro' as const,
      max_devices: 5,
      used_devices: 1,
      remaining_devices: 4,
      devices: [],
    }));
    const ledger = vi.fn(async () => ({
      owner_user_id: '1',
      total_exports: 4,
      clean_exports: 3,
      preview_exports: 1,
      upgrade_prompts: 0,
      by_kind: { pdf_translation: 4 },
      recent: [
        {
          receipt_id: 'rcpt_1',
          owner_user_id: '1',
          feature: 'pdf_relayout_full_export' as const,
          kind: 'pdf_translation' as const,
          title: 'Attention Paper (ZH)',
          mode: 'clean_export' as const,
          tier: 'pro' as const,
          pages: 15,
          created_at: 1_700_000_000,
          receipt_sha256: 'b'.repeat(64),
        },
      ],
    }));
    const certificate = vi.fn(async () => ({
      schema: 'tofu.studio-certificate/v1',
      issued_at: 1_700_000_000,
      owner_user_id: '1',
      tier: 'pro' as const,
      status: 'active' as const,
      seats: 1,
      max_devices: 5,
      used_devices: 1,
      total_verified_deliverables: 4,
      clean_exports: 3,
      preview_exports: 1,
      certificate_sha256: 'c'.repeat(64),
    }));

    const ctrl = createEditionPanelController(
      { status, activate, deactivate, devices, registerDevice, revokeDevice, ledger, certificate },
      document,
    );
    await ctrl.refresh();

    expect(document.querySelectorAll('.ed-receipt-row').length).toBe(1);
    expect(document.querySelectorAll('.ed-device-row').length).toBe(1);

    // Enroll current workstation
    document.querySelector<HTMLButtonElement>('[data-edition-enroll-device]')?.click();
    await vi.waitFor(() => expect(registerDevice).toHaveBeenCalledTimes(1));
    expect(document.querySelectorAll('.ed-device-row').length).toBe(2);

    // Revoke device
    document.querySelector<HTMLButtonElement>('[data-edition-revoke-device="ws_mac_01"]')?.click();
    await vi.waitFor(() => expect(revokeDevice).toHaveBeenCalledWith('ws_mac_01'));

    // Lab quote updates dynamically when selecting 50 seats + 3 years (-15%)
    choose('edCurrencyToggle', 'usd');
    choose('edQuoteSeats', '50');
    choose('edQuoteYears', '3');
    expect(document.querySelector('.ed-quote-total')?.textContent).toBe('$13,324');

    // Copy certificate calls Rust endpoint
    document.querySelector<HTMLButtonElement>('[data-edition-copy-cert]')?.click();
    await vi.waitFor(() => expect(certificate).toHaveBeenCalledTimes(1));

    ctrl.destroy();
  });

  it('renders self-hosted source builds as unrestricted Self-Hosted with active seal and unlimited devices', async () => {
    const status = vi.fn(async () => sampleStatus('self_hosted', false));
    const ctrl = createEditionPanelController({ status, activate: vi.fn(), deactivate: vi.fn() }, document);

    await ctrl.refresh();
    expect(document.getElementById('edHeroCard')?.dataset.tier).toBe('self_hosted');
    expect(document.getElementById('edTierName')?.textContent).toBe(t('settings.editionTierSelfHosted'));
    expect(document.getElementById('edStatusSeal')?.dataset.tone).toBe('active');
    expect(document.getElementById('edStatusSeal')?.textContent).toBe(t('settings.editionStatusSelfHosted'));
    expect(document.getElementById('edStatsStrip')?.textContent).toContain(t('settings.editionUnlimited'));
    expect(document.querySelector('[data-feature="paper_studio_clean_export"] .ed-verdict')?.getAttribute('data-verdict')).toBe('allowed');
    expect(document.querySelector('[data-feature="cloud_channel_relay"] .ed-verdict')?.getAttribute('data-verdict')).toBe('allowed');
    const adminLink = document.querySelector<HTMLAnchorElement>('[data-edition-admin-console]');
    expect(adminLink?.getAttribute('href')).toBe('/admin');
    ctrl.destroy();
  });

  it('hides the issuer console shortcut on commercial distribution builds', async () => {
    const status = vi.fn(async () => sampleStatus('community', false));
    const ctrl = createEditionPanelController({ status, activate: vi.fn(), deactivate: vi.fn() }, document);
    await ctrl.refresh();
    expect(document.querySelector('[data-edition-admin-console]')).toBeNull();
    ctrl.destroy();
  });
});
