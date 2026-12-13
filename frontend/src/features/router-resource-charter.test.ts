// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { createRouterResourceCharter } from './router-resource-charter';
import type { ResourceCharter, ResourceCharterPatchPayload } from './devices/hub-model';

function sampleCharter(strategy: ResourceCharter['strategy']): ResourceCharter {
  return {
    schema: 'tofu.resource-charter/v1',
    scope: 'project:/work/demo',
    strategy,
    allow_free_external_workers: true,
    auto_fallback_on_free_failure: true,
    worker_grants: {
      compute: true,
      storage: true,
      network: true,
      isolated_browser: true,
      desktop_nodes: [],
      personal_browser_domains: [],
    },
    updated_at_ms: Date.now(),
  };
}

afterEach(() => {
  document.body.replaceChildren();
  vi.restoreAllMocks();
});

describe('createRouterResourceCharter', () => {
  it('loads the current strategy and persists changes for the project path', async () => {
    const read = vi.fn(async (): Promise<{ charter: ResourceCharter; inherited_from_global: boolean }> => ({
      charter: sampleCharter('free_first'),
      inherited_from_global: true,
    }));
    const write = vi.fn(async (payload: ResourceCharterPatchPayload) => ({
      charter: sampleCharter(payload.strategy ?? 'balanced'),
      inherited_from_global: false,
    }));

    const ctrl = createRouterResourceCharter('/work/demo', { read, write });
    document.body.append(ctrl.el);

    try {
      const select = ctrl.el.querySelector<HTMLSelectElement>('select')!;
      await vi.waitFor(() => {
        expect(read).toHaveBeenCalledWith('/work/demo', expect.any(AbortSignal));
        expect(select.disabled).toBe(false);
        expect(select.value).toBe('free_first');
      });

      select.value = 'quality_first';
      select.dispatchEvent(new Event('change'));
      await vi.waitFor(() => {
        expect(write).toHaveBeenCalledWith({ path: '/work/demo', strategy: 'quality_first' });
        expect(select.value).toBe('quality_first');
      });
    } finally {
      ctrl.destroy();
    }
  });

  it('hides itself gracefully if the charter endpoint is unavailable', async () => {
    const ctrl = createRouterResourceCharter('/work/legacy', {
      read: vi.fn(async () => { throw new Error('404'); }),
      write: vi.fn(async () => { throw new Error('404'); }),
    });
    document.body.append(ctrl.el);

    try {
      await vi.waitFor(() => {
        expect(ctrl.el.hidden).toBe(true);
      });
    } finally {
      ctrl.destroy();
    }
  });
});
