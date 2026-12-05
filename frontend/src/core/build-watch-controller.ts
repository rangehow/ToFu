/** Project served build identities from the push channel into an update notice. */
interface BuildWatchControllerPorts {
  subscribeBuildId(listener: (buildId: string) => void): () => void;
  loadedBuildId(): string | null;
  showUpdateNotice(buildId: string | null): void;
  onError?(error: unknown): void;
}

function normalizedBuildId(value: string | null): string | null {
  if (!value || value.length > 180) return null;
  return /^main-[A-Za-z0-9_-]+\.js$/.test(value) ? value : null;
}

export function createBuildWatchController(ports: BuildWatchControllerPorts) {
  let unsubscribe: (() => void) | undefined;
  let destroyed = false;
  let availableBuildId: string | null = null;

  return {
    start() {
      if (destroyed || unsubscribe) return;
      unsubscribe = ports.subscribeBuildId(candidate => {
        if (destroyed) return;
        try {
          const served = normalizedBuildId(candidate);
          const loaded = normalizedBuildId(ports.loadedBuildId());
          if (!served || !loaded) return;
          const next = served === loaded ? null : served;
          if (next === availableBuildId) return;
          ports.showUpdateNotice(next);
          availableBuildId = next;
        } catch (error) {
          ports.onError?.(error);
        }
      });
    },
    destroy() {
      destroyed = true;
      unsubscribe?.();
      unsubscribe = undefined;
    },
  };
}
