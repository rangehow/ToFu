// @vitest-environment jsdom
import { afterEach, beforeAll, expect, it, vi } from 'vitest';
import { t } from '../../i18n';
import type { DevicesStore } from './live';
import type { ResourceChange } from './model';
import { openResourceChange } from './resource_change';

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () {
    if (!this.open) return;
    this.open = false;
    this.dispatchEvent(new Event('close'));
  };
});

afterEach(() => { document.body.replaceChildren(); });

it('reviews a stored resource change before confirming and refreshes its applied receipt', async () => {
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 4, revision: null, can_confirm: true,
    preview: { resource_id: 'service-metrics',
      intent: { operation: 'register_service', name: 'Metrics', endpoint: 'https://metrics.example.test/v1' } },
  };
  const confirm = vi.fn().mockResolvedValue({ ...draft, state: 'applied', revision: 5 });
  const refresh = vi.fn().mockResolvedValue(undefined);
  const store = { client: { resourceChange: vi.fn().mockResolvedValue(draft), confirmResourceChange: confirm }, refresh };
  const close = openResourceChange(store as unknown as DevicesStore, draft.id, vi.fn());
  try {
    await vi.waitFor(() => expect(document.querySelector('dialog')?.textContent).toContain('https://metrics.example.test/v1'));
    expect(confirm).not.toHaveBeenCalled();
    const button = [...document.querySelectorAll('dialog button')]
      .find(node => node.textContent === t('devicesPage.wizard.confirm')) as HTMLButtonElement;
    expect(button).toBeDefined();
    button.click();
    await vi.waitFor(() => expect(document.querySelector('dialog')?.textContent).toContain(t('devicesPage.change.applied')));
    expect(confirm).toHaveBeenCalledExactlyOnceWith(draft.id);
    expect(refresh).toHaveBeenCalledOnce();
  } finally {
    close();
  }
});
