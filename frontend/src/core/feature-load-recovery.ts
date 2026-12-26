/**
 * Responsibility: offer document recovery for failed lazy asset imports and
 * carry the feature entry across a reload the user chooses.
 * Entries: createFeatureLoadRecovery, installFeatureLoadRecovery, offerFeatureLoadRecovery.
 *
 * A failed dynamic import is cached by the browser module map for the whole
 * document lifetime, so retrying the same chunk URL cannot succeed — only a
 * reload clears it. The pending feature is re-invoked once after boot.
 */

export const FEATURE_LOAD_RECOVERY_POLICY = Object.freeze({
  reloadGuardKey: 'tofu:feature-load-reload',
  pendingFeatureKey: 'tofu:feature-load-pending',
  pendingMaxAgeMs: 5 * 60_000,
});

export interface FeatureLoadRecoveryPorts {
  now(): number;
  readValue(key: string): string | null;
  writeValue(key: string, value: string): void;
  removeValue(key: string): void;
  offerReload(onClick: () => void): void;
  reload(): void;
  onError?(error: unknown): void;
}

export interface FeatureLoadRecovery {
  isModuleLoadFailure(error: unknown): boolean;
  offerRecovery(feature: string, error: unknown): void;
  consumePendingFeature(): string | null;
}

// Bootstrap installs the document's one reload/replay authority. Nested route
// imports use this explicit port.
let installedRecovery: FeatureLoadRecovery | null = null;
export function installFeatureLoadRecovery(recovery: FeatureLoadRecovery): () => void {
  installedRecovery = recovery;
  return () => { if (installedRecovery === recovery) installedRecovery = null; };
}
export function offerFeatureLoadRecovery(feature: string, error: unknown): void {
  installedRecovery?.offerRecovery(feature, error);
}

const FEATURE_NAME_PATTERN = /^[A-Za-z_$][\w$]{0,119}$/;
const MODULE_LOAD_FAILURE_PATTERN =
  /dynamically imported module|module script failed/i;
const CSS_LOAD_FAILURE_PATTERN = /^Unable to preload CSS for /i;

function normalizedFeatureName(value: unknown): string | null {
  if (typeof value !== 'string' || !FEATURE_NAME_PATTERN.test(value)) {
    return null;
  }
  return value;
}

export function createFeatureLoadRecovery(
  ports: FeatureLoadRecoveryPorts,
): FeatureLoadRecovery {
  const reportError = (error: unknown): void => {
    try {
      ports.onError?.(error);
    } catch {
      // Self-healing is best-effort; diagnostics cannot own its state.
    }
  };

  const nowMs = (): number => {
    try {
      const value = ports.now();
      return Number.isFinite(value) ? Math.max(0, value) : 0;
    } catch (error: unknown) {
      reportError(error);
      return 0;
    }
  };

  const isDirectModuleLoadFailure = (error: unknown): boolean => {
    if (!(error instanceof Error)) return false;
    const message = typeof error.message === 'string' ? error.message : '';
    return CSS_LOAD_FAILURE_PATTERN.test(message)
      || (error instanceof TypeError && MODULE_LOAD_FAILURE_PATTERN.test(message));
  };

  const isModuleLoadFailure = (error: unknown): boolean => {
    const seen = new Set<unknown>();
    let current: unknown = error;
    while (current instanceof Error && !seen.has(current)) {
      if (isDirectModuleLoadFailure(current)) return true;
      seen.add(current);
      current = (current as Error & { cause?: unknown }).cause;
    }
    return false;
  };

  const offerRecovery = (feature: string, error: unknown): void => {
    const name = normalizedFeatureName(feature);
    if (!name || !isModuleLoadFailure(error)) return;
    try {
      ports.offerReload(() => {
        try {
          ports.writeValue(FEATURE_LOAD_RECOVERY_POLICY.reloadGuardKey, String(nowMs()));
          ports.writeValue(FEATURE_LOAD_RECOVERY_POLICY.pendingFeatureKey, name);
        } catch (storageError: unknown) {
          reportError(storageError);
        }
        ports.reload();
      });
    } catch (noticeError: unknown) {
      reportError(noticeError);
    }
  };

  const consumePendingFeature = (): string | null => {
    let name: string | null = null;
    try {
      name = ports.readValue(FEATURE_LOAD_RECOVERY_POLICY.pendingFeatureKey);
      ports.removeValue(FEATURE_LOAD_RECOVERY_POLICY.pendingFeatureKey);
    } catch (error: unknown) {
      reportError(error);
      return null;
    }
    const pending = normalizedFeatureName(name);
    if (!pending) return null;
    // The marker only makes sense immediately after the reload that wrote it;
    // an ancient marker must not re-open a panel in an unrelated session.
    try {
      const last = Number(ports.readValue(
        FEATURE_LOAD_RECOVERY_POLICY.reloadGuardKey) || 0);
      if (!Number.isFinite(last) || last <= 0
          || nowMs() - last > FEATURE_LOAD_RECOVERY_POLICY.pendingMaxAgeMs) {
        return null;
      }
    } catch (error: unknown) {
      reportError(error);
      return null;
    }
    return pending;
  };

  return Object.freeze({
    isModuleLoadFailure,
    offerRecovery,
    consumePendingFeature,
  });
}
