// @vitest-environment jsdom
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { t } from '../../i18n';
import type { DevicesClient } from './client';
import { openColab, type ColabInventory } from './colab';

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function showModal(this: HTMLDialogElement) { this.open = true; };
  HTMLDialogElement.prototype.close = function close(this: HTMLDialogElement, result?: string) {
    if (!this.open) return;
    this.open = false;
    this.returnValue = result ?? '';
    this.dispatchEvent(new Event('close'));
  };
});

afterEach(() => {
  document.body.replaceChildren();
  vi.restoreAllMocks();
});

describe('openColab graphical setup & zero-approval direct allocation', () => {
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

  it('saves Google Cloud Console JSON via GUI and launches GPU directly without approval modal', async () => {
    let inventory: ColabInventory = {
      configured: false,
      connected: false,
      suggested_redirect_uri: 'http://localhost:8000/api/v4/resources/colab/oauth/callback',
    };
    const configureColab = vi.fn(async () => {
      inventory = {
        configured: true,
        connected: true,
        client_id_preview: '1234567890…content.com',
        redirect_uri: 'http://localhost:8000/api/v4/resources/colab/oauth/callback',
        runtimes: [],
        runtime_specs: [
          { eligible: true, key: { variant: 'VARIANT_GPU', accelerator: 'T4', shape: 'SHAPE_STANDARD' } },
        ],
        active_allocations: [],
      };
      return {
        configured: true,
        redirect_uri: 'http://localhost:8000/api/v4/resources/colab/oauth/callback',
        client_id_preview: '1234567890…content.com',
      };
    });
    const allocateColab = vi.fn(async () => ({
      allocation_id: 'rch-0123456789abcdef0123456789abcdef',
      state: 'ready' as const,
      outcome: 'created',
      runtime: {
        name: 'runtimes/gpu-t4-direct',
        version: 'v1',
        runtimeSpec: { variant: 'VARIANT_GPU', accelerator: 'T4', shape: 'SHAPE_STANDARD' },
      },
    }));
    const createResourceChange = vi.fn();
    const client = {
      colabInventory: vi.fn(async () => inventory),
      configureColab,
      allocateColab,
      createResourceChange,
    } as unknown as DevicesClient;

    const close = openColab(client, false, vi.fn(), vi.fn(), vi.fn());
    try {
      await vi.waitFor(() => expect(document.querySelector('.rh-colab__uri')?.textContent)
        .toBe('http://localhost:8000/api/v4/resources/colab/oauth/callback'));

      const textarea = document.querySelector<HTMLTextAreaElement>('.rh-colab__textarea')!;
      textarea.value = JSON.stringify({
        web: { client_id: 'cid', client_secret: 'csec' },
      });
      textarea.dispatchEvent(new Event('input'));

      const saveBtn = [...document.querySelectorAll<HTMLButtonElement>('dialog button')]
        .find(b => b.textContent === t('devicesPage.colab.saveConfig'))!;
      saveBtn.click();

      await vi.waitFor(() => expect(configureColab).toHaveBeenCalledOnce());
      await vi.waitFor(() => expect(document.querySelector('.rh-colab__connected-banner')).not.toBeNull());

      const launchBtn = [...document.querySelectorAll<HTMLButtonElement>('dialog button')]
        .find(b => b.textContent === t('devicesPage.colab.launchDirect'))!;
      launchBtn.click();

      await vi.waitFor(() => expect(allocateColab).toHaveBeenCalledOnce());
      expect(createResourceChange).not.toHaveBeenCalled();
    } finally {
      close();
    }
  });
});
