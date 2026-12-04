// @vitest-environment jsdom
import { afterEach, beforeAll, expect, it, vi } from 'vitest';
import { t } from '../../i18n';
import { openColab } from './colab';
import type { DevicesClient } from './client';

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () {
    if (!this.open) return;
    this.open = false;
    this.dispatchEvent(new Event('close'));
  };
});

afterEach(() => { document.body.replaceChildren(); });

it('loads the linked account on demand and lists only provider-eligible specifications', async () => {
  const gpu = { variant: 'VARIANT_GPU', accelerator: 'T4', shape: 'SHAPE_STANDARD' };
  const colabInventory = vi.fn().mockResolvedValue({
    configured: true,
    connected: true,
    runtimes: [{ name: 'runtimes/assigned', runtimeSpec: gpu, version: 'v1' }],
    runtime_specs: [{ eligible: true, key: gpu },
      { eligible: false, key: { ...gpu, accelerator: 'hidden-ineligible-spec' } }],
  });
  const disconnectColab = vi.fn().mockResolvedValue({ connected: false });
  const close = openColab({ colabInventory, disconnectColab } as unknown as DevicesClient, false, vi.fn());
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain('runtimes/assigned'));
    expect(document.body.textContent).toContain(t('devicesPage.colab.specs'));
    expect(document.body.textContent).not.toContain('hidden-ineligible-spec');
    expect(colabInventory).toHaveBeenCalledOnce();
    const disconnect = Array.from(document.querySelectorAll('button'))
      .find(button => button.textContent === t('devicesPage.colab.disconnect'))!;
    disconnect.click();
    await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.colab.connect')));
    expect(disconnectColab).toHaveBeenCalledOnce();
    expect(document.body.textContent).not.toContain('runtimes/assigned');
  } finally {
    close();
  }
});
