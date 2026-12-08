/**
 * Apply a verified restart's new browser bundle without forcing the operator
 * to hard-refresh.
 *
 * A main-bundle change can only take effect through a document navigation.
 * The restart observer used to always leave a manual reload button because an
 * automatic reload could destroy an unsent composer draft or a pending
 * attachment. This owner keeps the automatic path only for a *safe* document:
 * visible, no composer draft, no pending attachment. Editors that install a
 * `beforeunload` guard still win because `location.reload()` triggers it and a
 * cancelled navigation leaves the manual reload offer in place.
 *
 * One boot identity may trigger at most one automatic navigation. If the
 * reload somehow keeps the old document, the next restart still works but the
 * same boot cannot loop.
 */

export const RESTART_BUNDLE_RELOAD_KEY = 'tofu:restart-bundle-reload';

export interface RestartBundleReloadPorts {
  hasComposerDraft(): boolean;
  isVisible(): boolean;
  readValue(key: string): string | null;
  writeValue(key: string, value: string): void;
  reload(): void;
  log?: Pick<Console, 'debug' | 'warn'>;
}

export interface RestartBundleReload {
  /** Returns true when this call started the navigation. */
  maybeReload(bootId: string | null | undefined): boolean;
}

export function installRestartBundleReload(
  ports: RestartBundleReloadPorts,
): RestartBundleReload {
  const report = (error: unknown): void => {
    try {
      ports.log?.warn('[RestartBundleReload] reload guard failed', error);
    } catch {
      // Diagnostics never block recovery.
    }
  };

  return Object.freeze({
    maybeReload(bootId: string | null | undefined) {
      const identity = typeof bootId === 'string' ? bootId.trim() : '';
      if (!identity || !ports.isVisible()) return false;
      try {
        if (ports.hasComposerDraft()) return false;
      } catch (error: unknown) {
        report(error);
        return false;
      }
      try {
        if (ports.readValue(RESTART_BUNDLE_RELOAD_KEY) === identity) return false;
        ports.writeValue(RESTART_BUNDLE_RELOAD_KEY, identity);
      } catch (error: unknown) {
        report(error);
        return false;
      }
      try {
        ports.reload();
        return true;
      } catch (error: unknown) {
        report(error);
        return false;
      }
    },
  });
}
