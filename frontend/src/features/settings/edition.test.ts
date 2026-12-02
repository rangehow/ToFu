// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from 'vitest';
import editionMarkup from '../../settings-panels/edition.html?raw';
import type { LicensingStatusResponse } from '../../api/endpoint-registry/licensing';
import { createEditionPanelController } from './edition';

function sampleStatus(tier: 'community' | 'pro', hasStored = false): LicensingStatusResponse {
  return {
    schema: 'tofu.commercial-entitlements/v1',
    tier,
    status: tier === 'pro' ? 'active' : 'community_default',
    subject: { owner_user_id: '1' },
    license_id: tier === 'pro' ? 'lic_pro_1' : null,
    key_id: tier === 'pro' ? '9f8e7d6c' : null,
    issued_at: tier === 'pro' ? 1_700_000_000 : null,
    expires_at: tier === 'pro' ? 1_900_000_000 : null,
    seats: 1,
    max_devices: tier === 'pro' ? 5 : 1,
    has_stored_license: hasStored,
    trusted_keys_configured: 1,
    features: {
      paper_studio_clean_export:
        tier === 'pro'
          ? { verdict: 'allowed' }
          : {
              verdict: 'preview_only',
              preview_limit: 'First 3 pages preview',
              upgrade_tier: 'pro',
              reason: 'Upgrade to Pro',
            },
      cloud_channel_relay:
        tier === 'pro'
          ? { verdict: 'allowed' }
          : { verdict: 'requires_upgrade', required_tier: 'pro', reason: 'Pro required' },
    },
  };
}

describe('settings/edition controller', () => {
  beforeEach(() => {
    document.body.innerHTML = editionMarkup;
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
    expect(document.querySelectorAll('.ed-feature-row').length).toBe(10);

    // Switch currency to USD
    document.querySelector<HTMLButtonElement>('[data-currency="usd"]')?.click();
    expect(document.querySelector('.ed-plan-card[data-tier="pro"] .ed-plan-price')?.textContent).toBe('$29');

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
    document.querySelector<HTMLButtonElement>('[data-currency="usd"]')?.click();
    document.querySelector<HTMLButtonElement>('[data-quote-seats="50"]')?.click();
    document.querySelector<HTMLButtonElement>('[data-quote-years="3"]')?.click();
    expect(document.querySelector('.ed-quote-total')?.textContent).toContain('$');

    // Copy certificate calls Rust endpoint
    document.querySelector<HTMLButtonElement>('[data-edition-copy-cert]')?.click();
    await vi.waitFor(() => expect(certificate).toHaveBeenCalledTimes(1));

    ctrl.destroy();
  });
});
