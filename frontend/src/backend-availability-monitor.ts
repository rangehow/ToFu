/**
 * Responsibility: own the page-lifetime backend-liveness verdict, prominent
 * offline presentation, confirmation/recovery timers, and wake callbacks.
 * Entry point: createBackendAvailabilityMonitor. Dependencies: injected
 * health, push, recovery, copy, DOM, clock, and logging ports only.
 */

import type {
  AvailabilityHealthProbeResponse,
  AvailabilityLogger,
  AvailabilitySchedule,
} from './availability-monitor-ports';
import {
  cleanupConnectivityHostFallback,
  mountConnectivityBannerFallback,
} from './connectivity-banner-fallback';
import { offerFeatureLoadRecovery } from './core/feature-load-recovery';

export type BackendAvailabilityPhase = 'online' | 'suspect' | 'offline';

export interface BackendPushReading {
  readonly connected?: boolean;
  readonly everConnected?: boolean;
  readonly downReason?: string | null;
  /** Timestamp of an actual inbound frame, never the reading's publication. */
  readonly lastInboundAt?: number;
}

export interface BackendAvailabilityCopy {
  backendOfflineTitle(): string;
  backendOfflineDescription(retrySeconds: number): string;
  networkOfflineTitle(): string;
  networkOfflineDescription(): string;
  offlineElapsed(duration: string): string;
  retryNow(): string;
  reloadPage(): string;
  snooze(): string;
  restoredTitle(): string;
  restoredDescription(): string;
  backendTitlePrefix(): string;
  networkTitlePrefix(): string;
}

export interface BackendAvailabilityRecoveryNotice {
  readonly title: string;
  readonly description: string;
  readonly durationMs: number;
}

export interface BackendAvailabilityPorts {
  readonly document: Document;
  readonly browserEvents: EventTarget;
  readonly schedule: AvailabilitySchedule;
  readonly copy: BackendAvailabilityCopy;
  readonly log: AvailabilityLogger;
  offlineIconHtml(): string;
  isVisible(): boolean;
  isNetworkOnline(): boolean;
  probeHealth(
    timeoutMs: number,
  ): Promise<AvailabilityHealthProbeResponse | null>;
  subscribePushReading(
    listener: (reading: BackendPushReading | null) => void,
  ): (() => void) | void;
  subscribePushReconnect(listener: () => void): (() => void) | void;
  nudgePushConnection(): unknown;
  probeStuckStreams(reason: string): unknown;
  recoverOfflineConversations(reason: string): unknown;
  revalidateOnResume(reason: string): unknown;
  notifyRecovery(notice: BackendAvailabilityRecoveryNotice): unknown;
}

export interface BackendAvailabilitySnapshot {
  readonly phase: BackendAvailabilityPhase;
  readonly consecutiveFailures: number;
  readonly probing: boolean;
  readonly offlineSince: number;
  readonly snoozedUntil: number;
  readonly started: boolean;
  readonly plannedInterruption: boolean;
}

export interface BackendAvailabilityMonitor {
  start(): void;
  probeNow(): void;
  snooze(): void;
  beginPlannedInterruption(): void;
  endPlannedInterruption(backendReachable: boolean): void;
  snapshot(): BackendAvailabilitySnapshot;
  /** Replays the current phase, then reports each phase change. */
  subscribe(listener: (phase: BackendAvailabilityPhase) => void): () => void;
  destroy(): void;
}

export const BACKEND_AVAILABILITY_POLICY = Object.freeze({
  confirmationFailures: 2,
  confirmationGapMs: 4_000,
  recoveryPollMs: 5_000,
  snoozeMs: 60_000,
  probeTimeoutMs: 4_000,
});

const OFFLINE_BANNER_ID = 'backend-offline-banner';
const COPY_KEYS = Object.freeze({
  backendOfflineTitle: 'conn.backendOfflineTitle',
  backendOfflineDescription: 'conn.backendOfflineDesc',
  networkOfflineTitle: 'conn.networkOfflineTitle',
  networkOfflineDescription: 'conn.networkOfflineDesc',
  offlineElapsed: 'conn.backendOfflineElapsed',
  retryNow: 'conn.backendRetryNow',
  reloadPage: 'conn.reloadPage',
  snooze: 'conn.backendSnooze',
  restoredTitle: 'conn.backendRestored',
  restoredDescription: 'conn.backendRestoredDesc',
  backendTitlePrefix: 'conn.backendOfflineTitlePrefix',
  networkTitlePrefix: 'conn.networkOfflineTitlePrefix',
});

const FALLBACK_COPY = Object.freeze({
  backendOfflineTitle: '暂时无法连接服务器',
  networkOfflineTitle: '本机网络已断开',
  networkOfflineDescription: '浏览器报告网络已断开。检查网络连接；恢复后页面会自动重连。',
  retryNow: '立即重试',
  reloadPage: '刷新页面',
  snooze: '暂时隐藏',
  restoredTitle: '连接已恢复',
  restoredDescription: '正在重新连接并同步进行中的对话…',
  backendTitlePrefix: '【连接中断】',
  networkTitlePrefix: '【网络断开】',
});

function formatDuration(milliseconds: number): string {
  const seconds = Math.max(0, Math.floor(milliseconds / 1_000));
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  const remainingSeconds = seconds % 60;
  if (minutes < 60) {
    return `${minutes}m${remainingSeconds > 0
      ? `${String(remainingSeconds).padStart(2, '0')}s`
      : ''}`;
  }
  const hours = Math.floor(minutes / 60);
  const remainingMinutes = minutes % 60;
  return `${hours}h${remainingMinutes > 0
    ? `${String(remainingMinutes).padStart(2, '0')}m`
    : ''}`;
}

export function createBackendAvailabilityMonitor(
  ports: BackendAvailabilityPorts,
): BackendAvailabilityMonitor {
  const browserDocument = ports.document;
  const state = {
    phase: 'online' as BackendAvailabilityPhase,
    consecutiveFailures: 0,
    probing: false,
    offlineSince: 0,
    snoozedUntil: 0,
    banner: null as HTMLDivElement | null,
    elapsedElement: null as HTMLSpanElement | null,
    originalTitle: null as string | null,
    confirmationTimer: null as number | null,
    recoveryPollTimer: null as number | null,
    elapsedTimer: null as number | null,
    started: false,
    generation: 0,
    lastPushInboundAt: 0,
    plannedInterruption: false,
  };
  let cleanups: Array<() => void> = [];
  const phaseListeners = new Set<(phase: BackendAvailabilityPhase) => void>();
  type ConnectivityBannerHost = typeof import('./connectivity-banner-host');
  let bannerSeq = 0;
  let bannerMountPending = false;
  let connectivityHostModule: ConnectivityBannerHost | null = null;
  let connectivityHostPromise: Promise<ConnectivityBannerHost> | null = null;

  const loadConnectivityHost = (): Promise<ConnectivityBannerHost> => {
    if (connectivityHostModule) return Promise.resolve(connectivityHostModule);
    if (!connectivityHostPromise) {
      connectivityHostPromise = import('./connectivity-banner-host').then(
        (host) => {
          connectivityHostModule = host;
          return host;
        },
        (error: unknown) => {
          connectivityHostPromise = null;
          throw error;
        },
      );
    }
    return connectivityHostPromise;
  };

  const setPhase = (next: BackendAvailabilityPhase): void => {
    if (state.phase === next) return;
    state.phase = next;
    for (const listener of [...phaseListeners]) {
      try {
        listener(next);
      } catch (error: unknown) {
        ports.log.error('[BackendAvailability] phase listener failed', error);
      }
    }
  };

  const subscribe = (
    listener: (phase: BackendAvailabilityPhase) => void,
  ): (() => void) => {
    phaseListeners.add(listener);
    listener(state.phase);
    return () => { phaseListeners.delete(listener); };
  };

  const copyOrFallback = (
    read: () => string,
    key: string,
    fallback: string,
  ): string => {
    try {
      const value = read();
      if (value && value !== key) return value;
    } catch (error: unknown) {
      ports.log.debug('[BackendAvailability] copy lookup failed', error);
    }
    return fallback;
  };

  const networkIsDown = (): boolean => !ports.isNetworkOnline();

  const backendOfflineDescription = (): string => copyOrFallback(
    () => ports.copy.backendOfflineDescription(
      Math.round(BACKEND_AVAILABILITY_POLICY.recoveryPollMs / 1_000),
    ),
    COPY_KEYS.backendOfflineDescription,
    `页面暂时无法获取最新状态，后台任务可能仍在运行。每 ${Math.round(
      BACKEND_AVAILABILITY_POLICY.recoveryPollMs / 1_000,
    )} 秒自动重试，恢复后会自动重连并同步结果。`,
  );

  const clearConfirmationTimer = (): void => {
    if (state.confirmationTimer === null) return;
    ports.schedule.clearTimeout(state.confirmationTimer);
    state.confirmationTimer = null;
  };

  const clearRecoveryPoll = (): void => {
    if (state.recoveryPollTimer === null) return;
    ports.schedule.clearInterval(state.recoveryPollTimer);
    state.recoveryPollTimer = null;
  };

  const clearElapsedTimer = (): void => {
    if (state.elapsedTimer === null) return;
    ports.schedule.clearInterval(state.elapsedTimer);
    state.elapsedTimer = null;
  };

  const hideBanner = (): void => {
    bannerSeq += 1;
    bannerMountPending = false;
    state.banner?.remove();
    if (connectivityHostModule) {
      connectivityHostModule.cleanupConnectivityHostIfEmpty(browserDocument);
    } else {
      cleanupConnectivityHostFallback(browserDocument);
    }
    state.banner = null;
    state.elapsedElement = null;
  };

  const restoreTitle = (): void => {
    if (state.originalTitle === null) return;
    try {
      browserDocument.title = state.originalTitle;
      state.originalTitle = null;
    } catch (error: unknown) {
      ports.log.debug('[BackendAvailability] title restore failed', error);
    }
  };

  const paintElapsed = (): void => {
    if (!state.elapsedElement) return;
    const duration = formatDuration(
      ports.schedule.now() - state.offlineSince,
    );
    state.elapsedElement.textContent = copyOrFallback(
      () => ports.copy.offlineElapsed(duration),
      COPY_KEYS.offlineElapsed,
      `连接中断 ${duration}`,
    );
  };

  const createActionButton = (
    label: string,
    onClick: () => void,
  ): HTMLButtonElement => {
    const button = browserDocument.createElement('button');
    button.type = 'button';
    button.className = 'tofu-connectivity-banner__btn';
    button.textContent = label;
    button.addEventListener('click', onClick);
    return button;
  };

  const offlineTitle = (): string => networkIsDown()
    ? copyOrFallback(
      ports.copy.networkOfflineTitle,
      COPY_KEYS.networkOfflineTitle,
      FALLBACK_COPY.networkOfflineTitle,
    )
    : copyOrFallback(
      ports.copy.backendOfflineTitle,
      COPY_KEYS.backendOfflineTitle,
      FALLBACK_COPY.backendOfflineTitle,
    );

  const offlineDescription = (): string => ` — ${networkIsDown()
    ? copyOrFallback(
      ports.copy.networkOfflineDescription,
      COPY_KEYS.networkOfflineDescription,
      FALLBACK_COPY.networkOfflineDescription,
    )
    : backendOfflineDescription()}`;

  const showBanner = (): void => {
    if (state.banner && (state.banner.isConnected || bannerMountPending)) {
      const title = state.banner.querySelector('strong');
      const description = state.banner.querySelector('.bom-desc');
      if (title) title.textContent = offlineTitle();
      if (description) description.textContent = offlineDescription();
      return;
    }
    browserDocument.getElementById(OFFLINE_BANNER_ID)?.remove();
    const banner = browserDocument.createElement('div');
    banner.id = OFFLINE_BANNER_ID;
    banner.className = 'tofu-connectivity-banner tofu-connectivity-banner--error';
    banner.setAttribute('role', 'alert');
    banner.setAttribute('aria-live', 'assertive');

    const icon = browserDocument.createElement('span');
    icon.className = 'tofu-connectivity-banner__icon';
    icon.innerHTML = ports.offlineIconHtml();
    const message = browserDocument.createElement('span');
    message.className = 'tofu-connectivity-banner__text';
    const title = browserDocument.createElement('strong');
    title.textContent = offlineTitle();
    const elapsed = browserDocument.createElement('span');
    elapsed.className = 'bom-elapsed';
    const description = browserDocument.createElement('span');
    description.className = 'bom-desc';
    description.textContent = offlineDescription();
    message.append(title, ' ', elapsed, description);
    const actions = browserDocument.createElement('span');
    actions.className = 'tofu-connectivity-banner__actions';
    actions.append(
      createActionButton(
        copyOrFallback(
          ports.copy.reloadPage,
          COPY_KEYS.reloadPage,
          FALLBACK_COPY.reloadPage,
        ),
        () => {
          try {
            browserDocument.defaultView?.location.reload();
          } catch (error: unknown) {
            ports.log.warn('[BackendAvailability] page reload failed', error);
          }
        },
      ),
      createActionButton(
        copyOrFallback(
          ports.copy.retryNow,
          COPY_KEYS.retryNow,
          FALLBACK_COPY.retryNow,
        ),
        () => probe('manual'),
      ),
      createActionButton(
        copyOrFallback(
          ports.copy.snooze,
          COPY_KEYS.snooze,
          FALLBACK_COPY.snooze,
        ),
        snooze,
      ),
    );
    banner.append(icon, message, actions);
    const seq = ++bannerSeq;
    state.banner = banner;
    state.elapsedElement = elapsed;
    paintElapsed();
    if (connectivityHostModule) {
      bannerMountPending = false;
      connectivityHostModule.mountConnectivityBanner(browserDocument, banner);
      return;
    }
    bannerMountPending = true;
    void loadConnectivityHost().then(
      (host) => {
        if (seq !== bannerSeq || state.banner !== banner) return;
        bannerMountPending = false;
        const existing = browserDocument.getElementById(OFFLINE_BANNER_ID);
        if (existing && existing !== banner) existing.remove();
        host.mountConnectivityBanner(browserDocument, banner);
      },
      (error: unknown) => {
        if (seq !== bannerSeq || state.banner !== banner) return;
        bannerMountPending = false;
        const existing = browserDocument.getElementById(OFFLINE_BANNER_ID);
        if (existing && existing !== banner) existing.remove();
        mountConnectivityBannerFallback(browserDocument, banner);
        ports.log.warn(
          '[BackendAvailability] connectivity banner host load failed; mounted inline fallback',
          error,
        );
        offerFeatureLoadRecovery('connectivityBanner', error);
      },
    );
  };

  const prefixTitle = (): void => {
    try {
      if (state.originalTitle === null) {
        state.originalTitle = browserDocument.title || '';
      }
      const prefix = networkIsDown()
        ? copyOrFallback(
          ports.copy.networkTitlePrefix,
          COPY_KEYS.networkTitlePrefix,
          FALLBACK_COPY.networkTitlePrefix,
        )
        : copyOrFallback(
          ports.copy.backendTitlePrefix,
          COPY_KEYS.backendTitlePrefix,
          FALLBACK_COPY.backendTitlePrefix,
        );
      browserDocument.title = `${prefix} ${state.originalTitle}`;
    } catch (error: unknown) {
      ports.log.debug('[BackendAvailability] title prefix failed', error);
    }
  };

  const runRecoveryCallback = (
    name: string,
    callback: () => unknown,
  ): void => {
    try {
      const result = callback();
      if (result && typeof (result as PromiseLike<unknown>).then === 'function') {
        void Promise.resolve(result).catch((error: unknown) => {
          ports.log.error(`[BackendAvailability] ${name} failed`, error);
        });
      }
    } catch (error: unknown) {
      ports.log.error(`[BackendAvailability] ${name} failed`, error);
    }
  };

  const fireRecovery = (reason: string): void => {
    runRecoveryCallback('push reconnect nudge', ports.nudgePushConnection);
    runRecoveryCallback(
      'stuck-stream probe',
      () => ports.probeStuckStreams(reason),
    );
    runRecoveryCallback(
      'offline-conversation recovery',
      () => ports.recoverOfflineConversations(reason),
    );
    runRecoveryCallback(
      'catalog revalidation',
      () => ports.revalidateOnResume(reason),
    );
  };

  const recover = (reason: string): void => {
    const downMilliseconds = ports.schedule.now()
      - (state.offlineSince || ports.schedule.now());
    setPhase('online');
    state.consecutiveFailures = 0;
    clearConfirmationTimer();
    clearRecoveryPoll();
    clearElapsedTimer();
    hideBanner();
    restoreTitle();
    ports.log.info(
      `[BackendAvailability] connection recovered (${reason}) after ${formatDuration(
        downMilliseconds,
      )}`,
    );
    runRecoveryCallback('recovery notice', () => ports.notifyRecovery({
      title: copyOrFallback(
        ports.copy.restoredTitle,
        COPY_KEYS.restoredTitle,
        FALLBACK_COPY.restoredTitle,
      ),
      description: copyOrFallback(
        ports.copy.restoredDescription,
        COPY_KEYS.restoredDescription,
        FALLBACK_COPY.restoredDescription,
      ),
      durationMs: 6_000,
    }));
    fireRecovery(reason);
  };

  const armRecoveryPoll = (): void => {
    if (state.recoveryPollTimer !== null) return;
    state.recoveryPollTimer = ports.schedule.setInterval(() => {
      if (!ports.isVisible()) return;
      void probe('poll');
    }, BACKEND_AVAILABILITY_POLICY.recoveryPollMs);
  };

  const armElapsedTimer = (): void => {
    if (state.elapsedTimer !== null) return;
    paintElapsed();
    state.elapsedTimer = ports.schedule.setInterval(() => {
      if (state.phase !== 'offline') return;
      if (!state.banner && state.snoozedUntil > 0
          && ports.schedule.now() >= state.snoozedUntil) {
        state.snoozedUntil = 0;
        showBanner();
      }
      paintElapsed();
    }, 1_000);
  };

  const goOffline = (reason: string): void => {
    setPhase('offline');
    state.offlineSince = ports.schedule.now();
    state.snoozedUntil = 0;
    clearConfirmationTimer();
    ports.log.error(
      `[BackendAvailability] connection unavailable (${reason}, ` +
      `${networkIsDown() ? 'browser_offline' : 'health_unreachable'}) after ` +
      `${state.consecutiveFailures} failed probes`,
    );
    showBanner();
    prefixTitle();
    armElapsedTimer();
    armRecoveryPoll();
  };

  const armConfirmationProbe = (): void => {
    clearConfirmationTimer();
    state.confirmationTimer = ports.schedule.setTimeout(() => {
      state.confirmationTimer = null;
      void probe('confirm');
    }, BACKEND_AVAILABILITY_POLICY.confirmationGapMs);
  };

  const handleDead = (reason: string): void => {
    state.consecutiveFailures += 1;
    if (state.phase === 'offline') return;
    if (state.phase === 'online') setPhase('suspect');
    if (state.consecutiveFailures
        >= BACKEND_AVAILABILITY_POLICY.confirmationFailures) {
      goOffline(reason);
      return;
    }
    ports.log.warn(
      `[BackendAvailability] probe ${state.consecutiveFailures}/` +
      `${BACKEND_AVAILABILITY_POLICY.confirmationFailures} failed (${reason}); ` +
      'confirming before alarm',
    );
    armConfirmationProbe();
  };

  const handleAlive = (reason: string): void => {
    state.consecutiveFailures = 0;
    if (state.phase === 'offline') {
      recover(reason);
      return;
    }
    if (state.phase === 'suspect') {
      setPhase('online');
      clearConfirmationTimer();
      ports.log.info(
        `[BackendAvailability] probe OK (${reason}); no alarm raised`,
      );
    }
  };

  async function probe(reason: string): Promise<void> {
    if (!state.started || state.probing || state.plannedInterruption) return;
    const generation = state.generation;
    state.probing = true;
    let alive = false;
    let verdictReason = reason;
    let deadline: number | null = null;
    try {
      const deadlinePromise = new Promise<null>(resolve => {
        deadline = ports.schedule.setTimeout(
          () => resolve(null),
          BACKEND_AVAILABILITY_POLICY.probeTimeoutMs,
        );
      });
      const response = await Promise.race([
        ports.probeHealth(BACKEND_AVAILABILITY_POLICY.probeTimeoutMs)
          .catch(() => null),
        deadlinePromise,
      ]);
      const status = Number(response?.status) || 0;
      if (status === 401 || status === 403) {
        alive = true;
        verdictReason = `proxy_auth_${status}`;
        ports.log.warn(
          `[BackendAvailability] health probe reached an outer proxy but was ` +
          `denied (HTTP ${status}); not evidence of a backend outage`,
        );
      } else {
        alive = response?.ok === true;
      }
    } catch (error: unknown) {
      ports.log.debug(
        `[BackendAvailability] health probe failed (${reason})`,
        error,
      );
    } finally {
      if (deadline !== null) {
        ports.schedule.clearTimeout(deadline);
        deadline = null;
      }
      if (generation === state.generation) state.probing = false;
    }
    if (!state.started || generation !== state.generation) return;
    if (alive) handleAlive(verdictReason);
    else handleDead(reason);
  }

  const markSuspect = (trigger: string): void => {
    if (!state.started || state.plannedInterruption
        || state.phase === 'offline') return;
    if (state.phase === 'suspect') {
      if (!state.probing && state.confirmationTimer === null) {
        void probe(`re_${trigger}`);
      }
      return;
    }
    setPhase('suspect');
    state.consecutiveFailures = 0;
    ports.log.warn(
      `[BackendAvailability] connection suspect (${trigger}); probing health`,
    );
    void probe(trigger);
  };

  const beginPlannedInterruption = (): void => {
    if (state.plannedInterruption) return;
    state.plannedInterruption = true;
    state.generation += 1;
    state.probing = false;
    setPhase('online');
    state.consecutiveFailures = 0;
    state.offlineSince = 0;
    state.snoozedUntil = 0;
    clearConfirmationTimer();
    clearRecoveryPoll();
    clearElapsedTimer();
    hideBanner();
    restoreTitle();
    browserDocument.documentElement.setAttribute(
      'data-tofu-planned-interruption',
      'true',
    );
    ports.log.info(
      '[BackendAvailability] planned interruption began; generic alarms paused',
    );
  };

  const endPlannedInterruption = (backendReachable: boolean): void => {
    if (!state.plannedInterruption) return;
    state.plannedInterruption = false;
    state.generation += 1;
    state.probing = false;
    state.consecutiveFailures = 0;
    state.offlineSince = 0;
    state.snoozedUntil = 0;
    clearConfirmationTimer();
    clearRecoveryPoll();
    clearElapsedTimer();
    hideBanner();
    restoreTitle();
    browserDocument.documentElement.removeAttribute(
      'data-tofu-planned-interruption',
    );
    if (backendReachable) {
      setPhase('online');
      ports.log.info(
        '[BackendAvailability] planned interruption ended; backend is reachable',
      );
      return;
    }
    setPhase('suspect');
    ports.log.warn(
      '[BackendAvailability] planned interruption ended without a liveness ' +
      'verdict; probing before raising an alarm',
    );
    void probe('planned_interruption_ended');
  };

  function snooze(): void {
    if (state.phase !== 'offline') return;
    state.snoozedUntil = ports.schedule.now()
      + BACKEND_AVAILABILITY_POLICY.snoozeMs;
    hideBanner();
    ports.log.info(
      `[BackendAvailability] banner snoozed for ` +
      `${BACKEND_AVAILABILITY_POLICY.snoozeMs / 1_000}s; polling continues`,
    );
  }

  const addListener = (
    target: EventTarget,
    type: string,
    listener: EventListener,
  ): void => {
    target.addEventListener(type, listener);
    cleanups.push(() => target.removeEventListener(type, listener));
  };

  const ownSubscription = (subscribe: () => (() => void) | void): void => {
    try {
      const unsubscribe = subscribe();
      if (typeof unsubscribe === 'function') cleanups.push(unsubscribe);
    } catch (error: unknown) {
      ports.log.error('[BackendAvailability] signal subscription failed', error);
    }
  };

  const acceptPushHeartbeat = (reading: BackendPushReading): boolean => {
    const receivedAt = reading.lastInboundAt;
    const age = ports.schedule.now() - Number(receivedAt);
    if (reading.connected !== true || typeof receivedAt !== 'number'
        || !Number.isFinite(receivedAt) || receivedAt <= state.lastPushInboundAt
        || age < 0 || age > BACKEND_AVAILABILITY_POLICY.probeTimeoutMs) return false;
    state.lastPushInboundAt = receivedAt;
    // New server bytes supersede any older pending HTTP failure. A bare open
    // socket or a re-published cached reading cannot provide this evidence.
    state.generation += 1;
    state.probing = false;
    handleAlive('push_heartbeat');
    return true;
  };

  const refreshOfflinePresentation = (): void => {
    if (state.phase !== 'offline') return;
    if (state.banner) showBanner();
    prefixTitle();
  };

  const start = (): void => {
    if (state.started) return;
    state.started = true;
    state.generation += 1;
    cleanups = [];
    ownSubscription(() => ports.subscribePushReading((reading) => {
      if (!reading || !state.started || state.plannedInterruption) return;
      if (reading.connected === false) {
        // Distinguish "never opened / handshake rejected / policy refused" from
        // an actual mid-session drop: repeated WS upgrade rejections (e.g. a
        // reverse proxy rejecting WS) must never trigger push_drop / /api/health
        // probe storms while HTTP requests remain healthy.
        if (reading.downReason === 'connecting'
            || reading.downReason === 'suspended'
            || reading.downReason === 'refused'
            || reading.downReason === 'handshake'
            || reading.everConnected === false
            || !ports.isVisible()) {
          return;
        }
        markSuspect('push_drop');
      } else if (!acceptPushHeartbeat(reading) && state.phase !== 'online') {
        void probe('push_reconnected');
      }
    }));
    ownSubscription(() => ports.subscribePushReconnect(() => {
      if (state.phase !== 'online') void probe('push_reopen');
    }));
    addListener(ports.browserEvents, 'offline', () => {
      refreshOfflinePresentation();
      markSuspect('browser_offline');
    });
    addListener(ports.browserEvents, 'online', () => {
      refreshOfflinePresentation();
      if (state.phase !== 'online') void probe('browser_online');
    });
    addListener(browserDocument, 'visibilitychange', () => {
      if (ports.isVisible() && state.phase !== 'online') void probe('visible');
    });
    addListener(ports.browserEvents, 'pageshow', () => {
      if (state.phase !== 'online') void probe('pageshow');
    });
  };

  const probeNow = (): void => {
    ports.log.info('[BackendAvailability] manual retry requested');
    void probe('manual');
  };

  const snapshot = (): BackendAvailabilitySnapshot => Object.freeze({
    phase: state.phase,
    consecutiveFailures: state.consecutiveFailures,
    probing: state.probing,
    offlineSince: state.offlineSince,
    snoozedUntil: state.snoozedUntil,
    started: state.started,
    plannedInterruption: state.plannedInterruption,
  });

  const destroy = (): void => {
    if (!state.started && cleanups.length === 0
        && !state.plannedInterruption) return;
    state.started = false;
    state.generation += 1;
    for (const cleanup of cleanups.splice(0).reverse()) {
      try {
        cleanup();
      } catch (error: unknown) {
        ports.log.warn('[BackendAvailability] cleanup failed', error);
      }
    }
    clearConfirmationTimer();
    clearRecoveryPoll();
    clearElapsedTimer();
    hideBanner();
    restoreTitle();
    setPhase('online');
    state.consecutiveFailures = 0;
    state.probing = false;
    state.offlineSince = 0;
    state.snoozedUntil = 0;
    state.lastPushInboundAt = 0;
    state.plannedInterruption = false;
    browserDocument.documentElement.removeAttribute(
      'data-tofu-planned-interruption',
    );
  };

  return Object.freeze({
    start,
    probeNow,
    snooze,
    beginPlannedInterruption,
    endPlannedInterruption,
    snapshot,
    subscribe,
    destroy,
  });
}
