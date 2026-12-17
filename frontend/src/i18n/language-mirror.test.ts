import { describe, expect, it, vi } from 'vitest';
import type { UiLanguageMirror } from '../api/endpoint-registry/users';
import { createLanguageMirror, type LanguageMirrorPorts, type LanguageMirrorStatus } from './language-mirror';
import type { UiLanguage } from './languages.generated';

const VALID_LANGUAGES = new Set<string>(['en', 'zh', 'ja']);

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

function flush(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

function makeHarness(overrides: Partial<LanguageMirrorPorts> = {}) {
  const statuses: LanguageMirrorStatus[] = [];
  const read = overrides.read ?? vi.fn<LanguageMirrorPorts['read']>(async () => ({ ownerId: 7, language: null, revision: 0 }));
  const initialize = overrides.initialize ?? vi.fn<LanguageMirrorPorts['initialize']>(
    async (owner, language) => ({ ownerId: owner, language, revision: 1 }),
  );
  const write = overrides.write ?? vi.fn<LanguageMirrorPorts['write']>(
    async (owner, language, revision) => ({ ownerId: owner, language, revision: revision + 1 }),
  );
  const ports: LanguageMirrorPorts = {
    owner: async () => 7,
    read,
    initialize,
    write,
    isConflict: () => false,
    isLanguage: (value): value is UiLanguage => typeof value === 'string' && VALID_LANGUAGES.has(value),
    status: (value) => statuses.push(value),
    ...overrides,
  };
  return { mirror: createLanguageMirror(ports), read, initialize, write, statuses };
}

describe('createLanguageMirror', () => {
  it('skips ports.initialize() and emits synced when read returns revision > 0 with matching language', async () => {
    const { mirror, read, initialize, statuses } = makeHarness({
      read: vi.fn(async () => ({ ownerId: 7, language: 'zh', revision: 3 })),
    });

    mirror.initialize('zh' as UiLanguage);
    await flush();

    expect(read).toHaveBeenCalledTimes(1);
    expect(initialize).not.toHaveBeenCalled();
    expect(statuses).toEqual(['pending', 'synced']);
  });

  it('skips ports.initialize() and emits mismatch when read returns revision > 0 with a differing language', async () => {
    const { mirror, read, initialize, statuses } = makeHarness({
      read: vi.fn(async () => ({ ownerId: 7, language: 'en', revision: 2 })),
    });

    mirror.initialize('zh' as UiLanguage);
    await flush();

    expect(read).toHaveBeenCalledTimes(1);
    expect(initialize).not.toHaveBeenCalled();
    expect(statuses).toEqual(['pending', 'mismatch']);
  });

  it('calls ports.initialize() once when read returns revision === 0', async () => {
    const { mirror, read, initialize, statuses } = makeHarness({
      read: vi.fn(async () => ({ ownerId: 7, language: null, revision: 0 })),
      initialize: vi.fn(async (owner, language) => ({ ownerId: owner, language, revision: 1 })),
    });

    mirror.initialize('ja' as UiLanguage);
    await flush();

    expect(read).toHaveBeenCalledTimes(1);
    expect(initialize).toHaveBeenCalledTimes(1);
    expect(initialize).toHaveBeenCalledWith(7, 'ja', expect.any(AbortSignal));
    expect(statuses).toEqual(['pending', 'synced']);
  });

  it('does not call ports.initialize() if disposed while read is in flight', async () => {
    const pendingRead = deferred<UiLanguageMirror>();
    let capturedSignal: AbortSignal | undefined;
    const { mirror, initialize, statuses } = makeHarness({
      read: vi.fn((signal) => { capturedSignal = signal; return pendingRead.promise; }),
    });

    mirror.initialize('en' as UiLanguage);
    await flush();
    expect(capturedSignal).toBeDefined();

    mirror.dispose();
    expect(capturedSignal?.aborted).toBe(true);
    pendingRead.resolve({ ownerId: 7, language: null, revision: 0 });
    await flush();

    expect(initialize).not.toHaveBeenCalled();
    expect(statuses).toEqual(['pending']);
  });
});
