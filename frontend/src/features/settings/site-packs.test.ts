// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import { destroySitePacks, renderSitePacks, sitePackInstall, sitePackRemove } from './site-packs';

describe('site-packs settings panel', () => {
  afterEach(() => {
    destroySitePacks();
    document.body.innerHTML = '';
    delete (featureRegistry as Record<string, unknown>).Api;
    delete (featureRegistry as Record<string, unknown>).t;
  });

  it('preserves the install success message after renderSitePacks rebuilds the panel', async () => {
    const list = vi.fn()
      .mockResolvedValueOnce({ packs: [] })
      .mockResolvedValueOnce({ packs: [{ id: 'demo', name: 'Demo', writable: true, layer: 'user' }] });
    const install = vi.fn().mockResolvedValue({});
    Object.assign(featureRegistry, {
      Api: { sitePacks: { list, install, remove: vi.fn() } },
      t: (key: string) => key,
    });
    document.body.innerHTML = '<div id="sitePacksList"></div>';

    await renderSitePacks();
    const input = document.getElementById('sitePackInput') as HTMLTextAreaElement;
    input.value = JSON.stringify({ id: 'demo' });

    await sitePackInstall();

    expect(install).toHaveBeenCalledWith({ id: 'demo' });
    expect(list).toHaveBeenCalledTimes(2);
    const msg = document.getElementById('sitePackMsg')!;
    expect(msg.textContent).toBe('settings.sitePackInstalled');
    expect(msg.className).toContain('ok');
  });

  it('reports the remove failure message key instead of install failure when remove rejects', async () => {
    const remove = vi.fn().mockRejectedValue('boom');
    Object.assign(featureRegistry, {
      Api: { sitePacks: { list: vi.fn().mockResolvedValue({ packs: [] }), install: vi.fn(), remove } },
      t: (key: string) => key,
    });
    document.body.innerHTML = '<div id="sitePacksList"></div>';

    await renderSitePacks();
    await sitePackRemove('demo');

    const msg = document.getElementById('sitePackMsg')!;
    expect(msg.textContent).toBe('settings.sitePackRemoveFail');
    expect(msg.className).toContain('err');
  });
});
