import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  availableWebInstall,
  captureWebInstallPrompt,
  clearWebInstallPrompt,
  webInstallChanges,
} from './web-install';

function deferred<T = void>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeInstallEvent(options: {
  prompt?: () => Promise<unknown>;
  userChoice?: Promise<unknown>;
} = {}) {
  const prompt = options.prompt ?? vi.fn().mockResolvedValue(undefined);
  const event = Object.assign(new Event('beforeinstallprompt'), {
    prompt,
    ...(options.userChoice ? { userChoice: options.userChoice } : {}),
  });
  return { event, prompt };
}

const flushMicrotasks = async () => {
  await Promise.resolve();
  await Promise.resolve();
};

let changes: number;
const onChange = () => {
  changes += 1;
};

beforeEach(() => {
  clearWebInstallPrompt();
  changes = 0;
  webInstallChanges.addEventListener('change', onChange);
});

afterEach(() => {
  webInstallChanges.removeEventListener('change', onChange);
  clearWebInstallPrompt();
  vi.restoreAllMocks();
});

describe('web-install', () => {
  it('starts unavailable and ignores events without a callable prompt', () => {
    expect(availableWebInstall()).toBeUndefined();

    captureWebInstallPrompt(new Event('beforeinstallprompt'));
    captureWebInstallPrompt(Object.assign(new Event('beforeinstallprompt'), { prompt: 'not-a-fn' }));

    expect(availableWebInstall()).toBeUndefined();
    expect(changes).toBe(0);
  });

  it('captures beforeinstallprompt lazily without invoking prompt until triggered', () => {
    const { event, prompt } = makeInstallEvent();
    captureWebInstallPrompt(event);

    expect(changes).toBe(1);
    expect(prompt).not.toHaveBeenCalled();
    expect(typeof availableWebInstall()).toBe('function');
  });

  it('consumes a captured prompt strictly once, clearing before prompt resolves', async () => {
    const pendingPrompt = deferred();
    const prompt = vi.fn(() => pendingPrompt.promise);
    captureWebInstallPrompt(makeInstallEvent({ prompt }).event);

    const triggerA = availableWebInstall()!;
    const triggerB = availableWebInstall()!;
    expect(changes).toBe(1);

    const firstRun = triggerA();
    expect(availableWebInstall()).toBeUndefined();
    expect(changes).toBe(2);
    expect(prompt).toHaveBeenCalledOnce();

    // Second invocation on either handle is a no-op while pending and after settling.
    await triggerA();
    await triggerB();
    expect(prompt).toHaveBeenCalledOnce();
    expect(changes).toBe(2);

    pendingPrompt.resolve();
    await firstRun;
    await triggerA();
    expect(prompt).toHaveBeenCalledOnce();
  });

  it('keeps the offer cleared and propagates rejection when prompt() rejects', async () => {
    const prompt = vi.fn().mockRejectedValue(new Error('gesture required'));
    captureWebInstallPrompt(makeInstallEvent({ prompt }).event);

    const trigger = availableWebInstall()!;
    await expect(trigger()).rejects.toThrow('gesture required');
    expect(availableWebInstall()).toBeUndefined();
    expect(prompt).toHaveBeenCalledOnce();
  });

  it('does not allow a stale trigger handle to invoke or clear a newer captured offer', async () => {
    const first = makeInstallEvent();
    const second = makeInstallEvent();

    captureWebInstallPrompt(first.event);
    const staleTrigger = availableWebInstall()!;

    captureWebInstallPrompt(second.event);
    expect(changes).toBe(2);

    await staleTrigger();
    expect(first.prompt).not.toHaveBeenCalled();
    expect(second.prompt).not.toHaveBeenCalled();
    expect(availableWebInstall()).toBeDefined();
    expect(changes).toBe(2);

    await availableWebInstall()!();
    expect(second.prompt).toHaveBeenCalledOnce();
    expect(availableWebInstall()).toBeUndefined();
  });

  it('clears the offer and notifies when userChoice resolves', async () => {
    const choice = deferred<{ outcome: string }>();
    captureWebInstallPrompt(makeInstallEvent({ userChoice: choice.promise }).event);
    expect(availableWebInstall()).toBeDefined();
    expect(changes).toBe(1);

    choice.resolve({ outcome: 'dismissed' });
    await flushMicrotasks();

    expect(availableWebInstall()).toBeUndefined();
    expect(changes).toBe(2);
  });

  it('clears the offer and notifies without unhandled rejection when userChoice rejects', async () => {
    const choice = deferred<unknown>();
    captureWebInstallPrompt(makeInstallEvent({ userChoice: choice.promise }).event);
    expect(changes).toBe(1);

    choice.reject(new Error('browser aborted'));
    await flushMicrotasks();

    expect(availableWebInstall()).toBeUndefined();
    expect(changes).toBe(2);
  });

  it('ignores userChoice settlement of a replaced or already-consumed offer', async () => {
    const firstChoice = deferred<unknown>();
    const secondChoice = deferred<unknown>();
    const second = makeInstallEvent({ userChoice: secondChoice.promise });

    captureWebInstallPrompt(makeInstallEvent({ userChoice: firstChoice.promise }).event);
    captureWebInstallPrompt(second.event);
    expect(changes).toBe(2);

    // Older offer settling must not clear the active newer offer.
    firstChoice.resolve({ outcome: 'dismissed' });
    await flushMicrotasks();
    expect(availableWebInstall()).toBeDefined();
    expect(changes).toBe(2);

    // Consuming the newer offer clears it immediately; later userChoice settlement is a no-op.
    await availableWebInstall()!();
    expect(second.prompt).toHaveBeenCalledOnce();
    expect(changes).toBe(3);

    secondChoice.resolve({ outcome: 'accepted' });
    await flushMicrotasks();
    expect(availableWebInstall()).toBeUndefined();
    expect(changes).toBe(3);
  });

  it('clearWebInstallPrompt drops the stored offer, notifies listeners, and invalidates prior handles', async () => {
    const { event, prompt } = makeInstallEvent();
    captureWebInstallPrompt(event);
    const trigger = availableWebInstall()!;
    expect(changes).toBe(1);

    clearWebInstallPrompt();
    expect(availableWebInstall()).toBeUndefined();
    expect(changes).toBe(2);

    await trigger();
    expect(prompt).not.toHaveBeenCalled();
  });
});
