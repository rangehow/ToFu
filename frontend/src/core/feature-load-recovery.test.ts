/** Asset failures offer recovery and persist a replay only on explicit reload. */
import { describe, expect, it, vi } from 'vitest';
import {
  createFeatureLoadRecovery, installFeatureLoadRecovery, offerFeatureLoadRecovery,
  FEATURE_LOAD_RECOVERY_POLICY,
} from './feature-load-recovery';

function controller({ storageWritable = true } = {}) {
  const values = new Map<string, string>();
  const offerReload = vi.fn<(onClick: () => void) => void>();
  const reload = vi.fn();
  const recovery = createFeatureLoadRecovery({
    now: () => 100_000, readValue: key => values.get(key) ?? null,
    writeValue: (key, value) => {
      if (!storageWritable) throw new Error('Storage disabled');
      values.set(key, value);
    },
    removeValue: key => { values.delete(key); },
    offerReload, reload,
  });
  return { recovery, values, offerReload, reload };
}

const cssFailure = new Error('Unable to preload CSS for /assets/studio.css');

describe('lazy graph asset recovery', () => {
  it('offers recovery through the installed shell and replays only after the user acts', () => {
    const { recovery, reload, values, offerReload } = controller();
    const uninstall = installFeatureLoadRecovery(recovery);
    try {
      offerFeatureLoadRecovery('openWorld', cssFailure);
      expect(offerReload).toHaveBeenCalledTimes(1);
      expect(reload).not.toHaveBeenCalled();
      expect(values.size).toBe(0);
      offerReload.mock.calls[0][0]();
      expect(reload).toHaveBeenCalledTimes(1);
      expect(values.get(FEATURE_LOAD_RECOVERY_POLICY.pendingFeatureKey)).toBe('openWorld');
      expect(recovery.consumePendingFeature()).toBe('openWorld');
      expect(recovery.consumePendingFeature()).toBeNull();
    } finally { uninstall(); }
    offerFeatureLoadRecovery('openWorld', cssFailure);
    expect(offerReload).toHaveBeenCalledTimes(1);
  });

  it('a superseded bootstrap disposer cannot clear a newer authority', () => {
    const first = controller(), second = controller();
    const removeFirst = installFeatureLoadRecovery(first.recovery);
    const removeSecond = installFeatureLoadRecovery(second.recovery);
    try {
      removeFirst();
      offerFeatureLoadRecovery('openWorld', cssFailure);
      expect(first.offerReload).not.toHaveBeenCalled();
      expect(second.offerReload).toHaveBeenCalledTimes(1);
    } finally { removeSecond(); }
  });

  it('recognizes Vite CSS preload failures and browser module load failures', () => {
    const { recovery, offerReload } = controller();
    for (const error of [new ReferenceError('Unknown feature binding'), new Error('Feature API failed'),
      new TypeError('Cannot read properties of undefined'), { message: cssFailure.message }]) {
      recovery.offerRecovery('openSettings', error);
    }
    expect(offerReload).not.toHaveBeenCalled();
    for (const error of [cssFailure, new TypeError('Failed to fetch dynamically imported module'),
      new TypeError('Importing a module script failed.'),
      new Error('wrapped', { cause: new TypeError('Failed to fetch dynamically imported module') })]) {
      recovery.offerRecovery('openSettings', error);
    }
    expect(offerReload).toHaveBeenCalledTimes(4);
  });

  it('recovery remains available when storage cannot persist the feature intent', () => {
    const { recovery, offerReload, reload } = controller({ storageWritable: false });
    recovery.offerRecovery('openSettings', cssFailure);
    expect(reload).not.toHaveBeenCalled();
    offerReload.mock.calls[0][0]();
    expect(reload).toHaveBeenCalledTimes(1);
    expect(recovery.consumePendingFeature()).toBeNull();
  });
});
