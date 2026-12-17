/**
 * Own config/catalog startup and recovery, not global transport policy.
 * Reads run together; config policy commits before routing. Transient failures
 * get six active-page retries with capped backoff, then wait for a real wake,
 * readiness signal or manual retry. Failed boot waits for explicit readiness;
 * permanent authorization/validation failures never auto-retry.
 */
export interface ModelPickerStartupPorts<Config, Routing> {
  loadConfig(signal: AbortSignal): Promise<Config>;
  loadRouting(signal: AbortSignal): Promise<Routing>;
  applyConfig(config: Config): void;
  applyRouting(routing: Routing): void;
  routingRevision?(routing: Routing): number | undefined;
  showFailure(error: unknown): void;
  onBootReady(callback: () => void): () => void;
  isActive?(): boolean;
  onActivityChange?(callback: () => void): () => void;
  isRoutingActive?(): boolean;
  onRoutingActivityChange?(callback: () => void): () => void;
  probeBootReady?(): Promise<boolean>;
  scheduleRetry?(callback: () => void, delayMs: number): unknown;
  cancelRetry?(handle: unknown): void;
}

function isBootGateError(error: unknown): boolean {
  const failure = error as { status?: number; code?: string } | null;
  return failure?.status === 503 && failure.code === 'server_booting';
}

function isTransient(error: unknown): boolean {
  const failure = error as { status?: number; code?: string } | null;
  if ([401, 403].includes(failure?.status ?? -1)) return false;
  if (['aborted', 'server_boot_failed'].includes(failure?.code ?? '')) return false;
  // A response-body read can fail after receiving HTTP 200 headers.
  if (['network', 'timeout'].includes(failure?.code ?? '')) return true;
  if (failure?.status !== undefined) return [0, 408, 429, 502, 503, 504].includes(failure.status);
  return error instanceof TypeError;
}

export function createModelPickerStartup<Config, Routing>(
  ports: ModelPickerStartupPorts<Config, Routing>,
): {
  load(): Promise<void>;
  refreshConfig(): Promise<void>;
  adoptRouting(routing: Routing): boolean;
  ensureRouting(): Promise<void>;
  recover(options?: { refreshIfLoaded?: boolean }): void;
  destroy(): void;
} {
  let disposed = false;
  let inFlight: Promise<void> | null = null;
  let controller: AbortController | null = null;
  let inFlightIncludesRouting = false;
  let waitingForRecovery = false;
  let waitingForBootReady = false;
  let bootReadyDuringRequest = false;
  let loaded = false;
  let readyDuringRequest = false;
  let fullRefreshRequestedDuringRequest = false;
  let routingDeferred = false;
  let routingLoaded = false;
  let routingWakePending = false;
  let forceRoutingPending = false;
  let pendingRoutingOnly = false;
  let retryAttempt = 0;
  let retryTimer: unknown = null;
  let bootProbeUsed = false;
  let refreshController: AbortController | null = null;
  let routingGeneration = 0;
  let acceptedRevision: number | undefined;
  let configApplied = false;
  let pendingRouting: { value: Routing } | null = null;
  let configGeneration = 0;
  let latestConfigRead: { generation: number; promise: Promise<void> } | null = null;
  const isActive = () => ports.isActive?.() !== false;
  const isRoutingActive = () => ports.isRoutingActive?.() !== false;
  const schedule = ports.scheduleRetry ?? ((callback, delayMs) => setTimeout(callback, delayMs));
  const cancel = ports.cancelRetry ?? (handle => clearTimeout(handle as ReturnType<typeof setTimeout>));

  const read = <T>(loader: (signal: AbortSignal) => Promise<T>, signal: AbortSignal): Promise<T> => {
    try { return loader(signal); } catch (error) { return Promise.reject(error); }
  };

  function projectAcceptedRouting(): void {
    if (disposed || !configApplied || !pendingRouting) return;
    const pending = pendingRouting;
    pendingRouting = null;
    ports.applyRouting(pending.value);
  }

  function readConfig(signal: AbortSignal) {
    const generation = ++configGeneration;
    const promise = read(ports.loadConfig, signal).then(value => {
      if (disposed || generation !== configGeneration) return;
      ports.applyConfig(value);
      if (disposed || generation !== configGeneration) return;
      configApplied = true;
      projectAcceptedRouting();
      // Coordination needs settlement, not a retained config response.
    });
    const request = { generation, promise };
    if (generation === configGeneration) latestConfigRead = request;
    return request;
  }

  function revisionOf(routing: Routing): number | undefined {
    const revision = ports.routingRevision?.(routing);
    return typeof revision === 'number' && Number.isSafeInteger(revision) && revision >= 0
      ? revision : undefined;
  }

  // Settings reads and commits enter the same projection as startup. A
  // committed response supersedes older in-flight reads, including errors;
  // equal revisions may still carry fresh availability/health controls.
  function adoptRouting(routing: Routing): boolean {
    if (disposed) return false;
    const revision = revisionOf(routing);
    if (revision !== undefined && acceptedRevision !== undefined && revision < acceptedRevision) return false;
    routingGeneration++;
    if (revision !== undefined) acceptedRevision = revision;
    routingLoaded = true;
    routingDeferred = false;
    routingWakePending = false;
    forceRoutingPending = false;
    if (pendingRoutingOnly) {
      waitingForRecovery = false;
      pendingRoutingOnly = false;
      cancelScheduledRetry();
    }
    pendingRouting = { value: routing };
    projectAcceptedRouting();
    return true;
  }

  function cancelScheduledRetry(): void {
    if (retryTimer === null) return;
    cancel(retryTimer);
    retryTimer = null;
  }

  function recover(options?: { refreshIfLoaded?: boolean }): void {
    if (disposed || !isActive()) return;
    const refreshIfLoaded = options?.refreshIfLoaded !== false;
    const shouldWakeDeferredRouting = routingDeferred && (isRoutingActive() || forceRoutingPending);
    if (inFlight) {
      if (waitingForRecovery || refreshIfLoaded) {
        readyDuringRequest = true;
        if (refreshIfLoaded) fullRefreshRequestedDuringRequest = true;
      }
      if (shouldWakeDeferredRouting && !inFlightIncludesRouting) {
        routingWakePending = true;
      }
    } else if (waitingForRecovery) {
      void runLoad({
        resetBudget: true,
        forceRouting: forceRoutingPending,
        routingOnly: pendingRoutingOnly && configApplied && !refreshIfLoaded,
      });
    } else if (loaded && refreshIfLoaded) {
      void runLoad({ resetBudget: true, forceRouting: false, routingOnly: false });
    } else if (shouldWakeDeferredRouting) {
      void runLoad({ resetBudget: true, forceRouting: forceRoutingPending, routingOnly: configApplied });
    }
  }
  const offBootReady = ports.onBootReady(() => {
    bootReadyDuringRequest = true;
    if (waitingForBootReady) {
      waitingForBootReady = false;
      waitingForRecovery = true;
    }
    recover({ refreshIfLoaded: true });
  });
  const offActivity = ports.onActivityChange?.(() => {
    if (!isActive()) cancelScheduledRetry();
    else recover({ refreshIfLoaded: false });
  });
  const offRoutingActivity = ports.onRoutingActivityChange?.(() => {
    if (!isRoutingActive()) {
      if (pendingRoutingOnly && !forceRoutingPending) {
        cancelScheduledRetry();
        waitingForRecovery = false;
        pendingRoutingOnly = false;
        routingDeferred = !routingLoaded;
      }
      return;
    }
    if (disposed || !isActive()) return;
    if (inFlight) {
      if (!inFlightIncludesRouting && routingDeferred) routingWakePending = true;
    } else if (routingDeferred) {
      void runLoad({ resetBudget: true, forceRouting: false, routingOnly: configApplied });
    } else if (waitingForRecovery) {
      void runLoad({
        resetBudget: false,
        forceRouting: false,
        routingOnly: pendingRoutingOnly && configApplied,
      });
    }
  });

  function runLoad(options: {
    resetBudget: boolean;
    forceRouting: boolean;
    routingOnly: boolean;
  }): Promise<void> {
    const { resetBudget, forceRouting, routingOnly } = options;
    if (disposed) return Promise.resolve();
    if (inFlight) return inFlight;
    cancelScheduledRetry();
    if (resetBudget) retryAttempt = 0;
    const includeRouting = routingOnly || forceRouting || isRoutingActive();
    if (!isActive()) {
      waitingForRecovery = true;
      pendingRoutingOnly = routingOnly;
      if (forceRouting) forceRoutingPending = true;
      if (!includeRouting) routingDeferred = true;
      return Promise.resolve();
    }
    const skipConfig = routingOnly && configApplied;
    readyDuringRequest = false;
    fullRefreshRequestedDuringRequest = false;
    bootReadyDuringRequest = false;
    waitingForBootReady = false;
    pendingRoutingOnly = skipConfig;
    inFlightIncludesRouting = includeRouting;
    if (forceRouting) forceRoutingPending = true;
    if (includeRouting) {
      routingDeferred = false;
      routingWakePending = false;
    } else {
      routingDeferred = true;
    }
    controller = new AbortController();
    const signal = controller.signal;
    const routingAtStart = routingGeneration;
    const initialConfig = skipConfig ? null : readConfig(signal);
    const configPromise: Promise<void> = initialConfig ? initialConfig.promise : Promise.resolve();
    const routingPromise: Promise<Routing | undefined> = includeRouting
      ? read(ports.loadRouting, signal)
      : Promise.resolve(undefined);
    inFlight = Promise.allSettled([configPromise, routingPromise]).then(async results => {
      // A post-save config refresh can supersede startup while its routing
      // read is pending. Join the current policy before painting that catalog.
      let configRead = initialConfig ?? latestConfigRead;
      let configResult = results[0];
      while (!disposed && latestConfigRead && configRead !== latestConfigRead) {
        configRead = latestConfigRead;
        [configResult] = await Promise.allSettled([configRead.promise]);
      }
      if (disposed) return;
      const routing = results[1];
      const currentRoutingRead = includeRouting && routingAtStart === routingGeneration;
      const failed = [configResult, ...(currentRoutingRead ? [routing] : [])]
        .filter(result => result.status === 'rejected');
      if (failed.length) {
        const failure = failed.find(result => [401, 403].includes(result.reason?.status))
          ?? failed.find(result => !isTransient(result.reason)) ?? failed[0];
        waitingForBootReady = failure.reason?.code === 'server_boot_failed';
        waitingForRecovery = isTransient(failure.reason);
        if (!waitingForRecovery) {
          if (pendingRouting) routingLoaded = false;
          pendingRouting = null;
          pendingRoutingOnly = false;
          forceRoutingPending = false;
          routingDeferred = false;
          routingWakePending = false;
        }
        if (configResult.status === 'rejected' && [401, 403].includes(configResult.reason?.status)) {
          configApplied = false;
        }
        // Only explicit boot readiness can revive a latched boot failure.
        // Remember it even if the old failed response finishes afterward.
        if (waitingForBootReady && bootReadyDuringRequest) {
          waitingForBootReady = false;
          waitingForRecovery = true;
        }
        // Permanent failures cannot be revived by unrelated availability events.
        if (!waitingForRecovery) loaded = false;
        if (waitingForRecovery && skipConfig && !forceRoutingPending && !isRoutingActive()) {
          waitingForRecovery = false;
          pendingRoutingOnly = false;
          routingDeferred = !routingLoaded;
        }
        if (!isBootGateError(failure.reason)) ports.showFailure(failure.reason);
        if (isBootGateError(failure.reason) && !bootProbeUsed && ports.probeBootReady) {
          bootProbeUsed = true;
          void ports.probeBootReady().then(ready => {
            if (ready) recover();
          }).catch(() => { /* The bounded retry survives a failed probe. */ });
        }
        return;
      }
      if (includeRouting && routing.status === 'fulfilled') {
        const revision = revisionOf(routing.value as Routing);
        if (currentRoutingRead || (revision !== undefined
            && acceptedRevision !== undefined && revision > acceptedRevision)) {
          adoptRouting(routing.value as Routing);
        }
      }
      if (includeRouting) {
        forceRoutingPending = false;
        routingWakePending = false;
      }
      pendingRoutingOnly = false;
      waitingForRecovery = false;
      loaded = true;
      retryAttempt = 0;
      bootProbeUsed = false;
    }).catch(error => {
      pendingRouting = null;
      routingLoaded = false;
      routingDeferred = false;
      routingWakePending = false;
      forceRoutingPending = false;
      pendingRoutingOnly = false;
      waitingForRecovery = false;
      waitingForBootReady = false;
      loaded = false;
      if (!disposed) ports.showFailure(error);
    }).finally(() => {
      inFlight = null;
      controller = null;
      inFlightIncludesRouting = false;
      if (disposed || !isActive()) return;
      if (waitingForRecovery) {
        if (readyDuringRequest) {
          void runLoad({
            resetBudget: false,
            forceRouting: forceRoutingPending,
            routingOnly: pendingRoutingOnly && configApplied && !fullRefreshRequestedDuringRequest,
          });
        } else if (retryAttempt < 6) {
          const delayMs = Math.min(1000 * 2 ** retryAttempt++, 30_000);
          retryTimer = schedule(() => {
            retryTimer = null;
            void runLoad({
              resetBudget: false,
              forceRouting: forceRoutingPending,
              routingOnly: pendingRoutingOnly && configApplied,
            });
          }, delayMs);
        }
        return;
      }
      if (routingWakePending && routingDeferred && (forceRoutingPending || isRoutingActive())) {
        const force = forceRoutingPending;
        routingWakePending = false;
        void runLoad({ resetBudget: true, forceRouting: force, routingOnly: configApplied });
      }
    });
    return inFlight;
  }

  function load(): Promise<void> {
    return runLoad({ resetBudget: true, forceRouting: false, routingOnly: false });
  }

  function ensureRouting(): Promise<void> {
    if (disposed || (routingLoaded && !routingDeferred)) return Promise.resolve();
    if (inFlight) {
      if (inFlightIncludesRouting) return inFlight;
      routingDeferred = true;
      routingWakePending = true;
      forceRoutingPending = true;
      return inFlight.then(() => inFlight ?? undefined);
    }
    return runLoad({ resetBudget: true, forceRouting: true, routingOnly: configApplied });
  }

  /* Settings Save already committed the routing authority, so only the misc
   * config projection can have changed. Going through load() would refetch the
   * whole ~550KB aggregate and re-apply an authority the caller holds, adding
   * a round trip plus main-thread parse cost to the save the user is watching.
   * A failed refresh falls back to the full startup pass so the established
   * retry/readiness ladder keeps owning recovery. */
  async function refreshConfig(): Promise<void> {
    if (disposed) return;
    refreshController?.abort();
    refreshController = new AbortController();
    const current = refreshController;
    const request = readConfig(current.signal);
    try {
      await request.promise;
    } catch (error) {
      if (!disposed && refreshController === current && request.generation === configGeneration) void load();
      throw error;
    } finally {
      if (refreshController === current) refreshController = null;
    }
  }

  return {
    load,
    refreshConfig,
    adoptRouting,
    ensureRouting,
    recover,
    destroy() {
      if (disposed) return;
      disposed = true;
      latestConfigRead = null;
      pendingRouting = null;
      routingDeferred = false;
      routingWakePending = false;
      forceRoutingPending = false;
      pendingRoutingOnly = false;
      controller?.abort();
      refreshController?.abort();
      cancelScheduledRetry();
      offBootReady();
      offActivity?.();
      offRoutingActivity?.();
    },
  };
}
