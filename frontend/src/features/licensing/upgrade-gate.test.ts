// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import {
  resolveBrowserWorkstationIdentity,
  runStudioExportGate,
  type StudioExportGatePorts,
} from './upgrade-gate';
import type { ExportGateEvaluation, LicensingStatusResponse } from '../../api/endpoint-registry/licensing';

function makeEval(allowed: boolean): ExportGateEvaluation {
  return {
    feature: 'pdf_relayout_full_export',
    kind: 'pdf_translation',
    tier: allowed ? 'pro' : 'community',
    status: allowed ? 'active' : 'community_default',
    allowed,
    mode: allowed ? 'clean_export' : 'preview_only',
    preview_limit: allowed ? null : 'First 3 pages layout-preserved preview',
    watermark_text: allowed ? null : 'Community Preview',
    upgrade_tier: allowed ? null : 'pro',
    reason: allowed ? null : 'Upgrade to Pro for clean export',
    receipt: {
      receipt_id: 'rcpt_1',
      owner_user_id: '1',
      feature: 'pdf_relayout_full_export',
      kind: 'pdf_translation',
      title: 'Attention Paper',
      mode: allowed ? 'clean_export' : 'preview_only',
      tier: allowed ? 'pro' : 'community',
      pages: 12,
      created_at: 1_700_000_000,
      receipt_sha256: 'a'.repeat(64),
    },
    ledger: {
      owner_user_id: '1',
      total_exports: 1,
      clean_exports: allowed ? 1 : 0,
      preview_exports: allowed ? 0 : 1,
      upgrade_prompts: 0,
      by_kind: { pdf_translation: 1 },
      recent: [],
    },
  };
}

describe('studio commercial export gate', () => {
  it('executes clean export immediately for Pro/Lab owners without showing modal', async () => {
    const onProceed = vi.fn();
    const ports: StudioExportGatePorts = {
      exportGate: vi.fn().mockResolvedValue(makeEval(true)),
      activate: vi.fn(),
    };
    await runStudioExportGate({
      kind: 'pdf_translation',
      title: 'Attention Paper',
      pages: 12,
      ports,
      onProceed,
    });
    expect(onProceed).toHaveBeenCalledWith('clean', expect.objectContaining({ allowed: true }));
    expect(document.querySelector('.studio-gate-sheet')).toBeNull();
  });

  it('shows preview vs inline Ed25519 unlock sheet for Community and unlocks in-place', async () => {
    const onProceed = vi.fn();
    const exportGate = vi
      .fn()
      .mockResolvedValueOnce(makeEval(false))
      .mockResolvedValueOnce(makeEval(true));
    const activate = vi.fn().mockResolvedValue({
      schema: 'tofu.commercial-entitlements/v1',
      tier: 'pro',
      status: 'active',
      subject: { owner_user_id: '1' },
      seats: 1,
      features: {},
    } satisfies LicensingStatusResponse);

    const pending = runStudioExportGate({
      kind: 'pdf_translation',
      title: 'Attention Paper',
      pages: 12,
      ports: { exportGate, activate },
      onProceed,
    });

    await vi.waitFor(() => {
      expect(document.querySelector('.studio-gate-sheet')).not.toBeNull();
    });

    const toggleVault = document.querySelector<HTMLButtonElement>('[data-studio-gate-action="toggle-vault"]');
    toggleVault?.click();
    const input = document.querySelector<HTMLTextAreaElement>('.studio-gate-vault-input');
    expect(input).not.toBeNull();
    if (input) input.value = 'tofu.license.v1.eyJ0ZXN0IjoxfQ.c2ln';

    const activateBtn = document.querySelector<HTMLButtonElement>('[data-studio-gate-action="activate"]');
    activateBtn?.click();

    await pending;
    expect(activate).toHaveBeenCalledWith('tofu.license.v1.eyJ0ZXN0IjoxfQ.c2ln');
    expect(onProceed).toHaveBeenCalledWith('clean', expect.objectContaining({ allowed: true }));
    expect(document.querySelector('.studio-gate-sheet')).toBeNull();
  });

  it('keeps a denied export open after activation and leaves preview to the user', async () => {
    const onProceed = vi.fn();
    const pending = runStudioExportGate({
      kind: 'pdf_translation', title: 'Test',
      ports: { exportGate: vi.fn().mockResolvedValue(makeEval(false)), activate: vi.fn() },
      onProceed,
    });
    await vi.waitFor(() => expect(document.querySelector('.studio-gate-sheet')).not.toBeNull());
    document.querySelector<HTMLButtonElement>('[data-studio-gate-action="toggle-vault"]')!.click();
    document.querySelector<HTMLTextAreaElement>('.studio-gate-vault-input')!.value = 'test';
    document.querySelector<HTMLButtonElement>('[data-studio-gate-action="activate"]')!.click();
    await vi.waitFor(() => expect(document.querySelector('.studio-gate-vault-msg')?.textContent).toContain('Upgrade'));
    expect(onProceed).not.toHaveBeenCalled();
    document.querySelector<HTMLButtonElement>('[data-studio-gate-action="preview"]')!.click();
    await pending;
    expect(onProceed).toHaveBeenCalledOnce();
  });

  it('allows Community users to continue with free preview without blocking work', async () => {
    const onProceed = vi.fn();
    const ports: StudioExportGatePorts = {
      exportGate: vi.fn().mockResolvedValue(makeEval(false)),
      activate: vi.fn(),
    };
    const pending = runStudioExportGate({
      kind: 'slides_pptx',
      title: 'NeurIPS Deck',
      ports,
      onProceed,
    });

    await vi.waitFor(() => {
      expect(document.querySelector('.studio-gate-sheet')).not.toBeNull();
    });
    const previewBtn = document.querySelector<HTMLButtonElement>('[data-studio-gate-action="preview"]');
    previewBtn?.click();
    await pending;
    expect(onProceed).toHaveBeenCalledWith('preview', expect.objectContaining({ allowed: false }));
  });

  it('derives a stable local workstation identity', () => {
    const first = resolveBrowserWorkstationIdentity();
    const second = resolveBrowserWorkstationIdentity();
    expect(first.device_id).toBe(second.device_id);
    expect(first.device_id.startsWith('ws_')).toBe(true);
    expect(first.label.length).toBeGreaterThan(0);
  });
});
