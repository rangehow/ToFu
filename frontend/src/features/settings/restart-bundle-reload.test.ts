import { describe, expect, it, vi } from 'vitest';
import {
  RESTART_BUNDLE_RELOAD_KEY,
  installRestartBundleReload,
  type RestartBundleReloadPorts,
} from './restart-bundle-reload';

function harness(overrides: Partial<RestartBundleReloadPorts> = {}) {
  const values = new Map<string, string>();
  const reload = vi.fn();
  const ports: RestartBundleReloadPorts = {
    hasComposerDraft: () => false,
    isVisible: () => true,
    readValue: (key) => values.get(key) ?? null,
    writeValue: (key, value) => { values.set(key, value); },
    reload,
    ...overrides,
  };
  return { owner: installRestartBundleReload(ports), reload, values };
}

describe('restart bundle reload', () => {
  it('navigates once for a verified boot with no draft or attachment', () => {
    const { owner, reload, values } = harness();
    expect(owner.maybeReload('boot-one')).toBe(true);
    expect(reload).toHaveBeenCalledOnce();
    expect(values.get(RESTART_BUNDLE_RELOAD_KEY)).toBe('boot-one');
    expect(owner.maybeReload('boot-one')).toBe(false);
    expect(reload).toHaveBeenCalledOnce();
  });

  it('never navigates while the composer owns unsent work', () => {
    const { owner, reload } = harness({ hasComposerDraft: () => true });
    expect(owner.maybeReload('boot-one')).toBe(false);
    expect(reload).not.toHaveBeenCalled();
  });

  it('leaves a background tab alone; the manual reload offer remains', () => {
    const { owner, reload } = harness({ isVisible: () => false });
    expect(owner.maybeReload('boot-one')).toBe(false);
    expect(reload).not.toHaveBeenCalled();
  });

  it('does not require storage to start a safe navigation', () => {
    const { owner, reload, values } = harness({
      writeValue: () => { throw new Error('blocked storage'); },
    });
    expect(owner.maybeReload('boot-one')).toBe(false);
    expect(reload).not.toHaveBeenCalled();

    const fallbackReload = vi.fn();
    const second = harness({
      readValue: () => null,
      writeValue: (key, value) => { values.set(key, value); },
      reload: fallbackReload,
    });
    expect(second.owner.maybeReload('boot-two')).toBe(true);
    expect(fallbackReload).toHaveBeenCalledOnce();
  });

  it('treats a missing boot identity as not verified', () => {
    const { owner, reload } = harness();
    expect(owner.maybeReload(null)).toBe(false);
    expect(owner.maybeReload('   ')).toBe(false);
    expect(reload).not.toHaveBeenCalled();
  });
});
