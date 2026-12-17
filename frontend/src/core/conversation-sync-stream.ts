/** SSE open, event ingestion, change application, silence timer, reconnect backoff, and health reporting. */
import {
  CONVERSATION_SYNC_STREAM_POLICY,
  ConversationSyncContractError,
  assertConversationSyncSchema,
  decodeConversationSyncEvent,
  type AttemptEvent,
  type ConnectionHealth,
  type ConversationChange,
  type ConversationSyncEvent,
  type ConversationSyncSnapshot,
  type TurnProjectionChange,
} from '../api/conversation-sync.generated';
import { createLifecycleScope, type LifecycleScope } from '../lifecycle';
import { conversationConnectionHealth, SERVER_REPORTED_DEGRADATION } from './connection-health';
import {
  CONVERSATION_STREAM_EVENT_NAMES,
  conversationStreamRetryDelayMs,
  type ConversationEventSource,
  type ConversationEventSourceFactory,
} from './conversation-event-multiplexer';
import { notifyObserver } from './observer';
import {
  conversationLoadBudget, type ConversationSnapshotViewport,
} from './conversation-load-budget';
import { record, type JsonRecord } from './conversation-sync-history';

/** A stream that delivered no valid frame within reconnectGraceMs. */
export const STREAM_STALL_REASON = 'heartbeat-timeout';

export interface ConversationSyncStreamHost {
  readonly conversationId: string;
  readonly closed: boolean;
  terminalStatus: number | null;
  terminalContractError: ConversationSyncContractError | null;
  shouldConnect: boolean;
  readonly suspended: boolean;
  snapshotRequired: boolean;
  readonly snapshotPromise: Promise<ConversationSyncSnapshot> | null;
  conversationRevision: number;
  sequence: number;
  cursorValue: string;
  readonly serverBootId: string;
  roundRevision: number;
  snapshotViewport(): ConversationSnapshotViewport | undefined;
  readonly eventSourceFactory: ConversationEventSourceFactory;
  onAttemptEvent(event: AttemptEvent, receivedAt: number, serverPublishedAt: number): boolean;
  readonly onDebugFrame?: (conversationId: string, frame: JsonRecord) => void;
  onTurnDelta(delta: JsonRecord): boolean;
  readonly onProtocolError?: (error: Error) => void;
  readonly onHealth?: (conversationId: string, health: ConnectionHealth, demand?: 'heartbeat') => void;
  readonly onPushWithheld?: (withheld: boolean) => void;
  readonly onStreamOpened?: () => void;
  readonly onTerminalNotFound?: (conversationId: string) => void;
  resume(): Promise<void>;
  hydrate(connect: boolean): Promise<ConversationSyncSnapshot>;
  recover(reason: string): Promise<ConversationSyncSnapshot>;
  settleHeadWaiters(streamLost?: boolean): void;
}

/** Owns the live EventSource lifecycle, frame decoding/application, silence deadline, retries, and health state. */
export class ConversationSyncStreamController {
  private readonly host: ConversationSyncStreamHost;
  private source: ConversationEventSource | null = null;
  private sourceScope: LifecycleScope | null = null;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private silenceTimer: ReturnType<typeof setTimeout> | null = null;
  private generation = 0;
  private retryCount = 0;
  private heartbeatMismatchCount = 0;
  private lastFrameAt: number | undefined;
  private sourceOpenedAt = 0;
  /* Set by the silence deadline; only a valid frame or released demand clears
   * it, so a reconnect cannot present a stalled stream as a transient one. */
  private stalled = false;
  private hasPublishedHealth = false;
  private protocolErrorRevision: number | null = null;
  private readonly seenProtocolErrors = new Set<string>();

  constructor(host: ConversationSyncStreamHost) {
    this.host = host;
  }

  get connected(): boolean {
    return this.source !== null;
  }

  get hasReconnectTimer(): boolean {
    return this.reconnectTimer !== null;
  }

  get currentRetryCount(): number {
    return this.retryCount;
  }

  get isStalled(): boolean {
    return this.stalled;
  }

  incrementRetryCount(): void {
    this.retryCount += 1;
  }

  clearStalled(): void {
    this.stalled = false;
  }

  resetHeartbeatMismatch(): void {
    this.heartbeatMismatchCount = 0;
  }

  /** Announce idle only after the owning runtime has published this instance. */
  announceInitialHealth(): void {
    if (this.host.closed || this.hasPublishedHealth) return;
    this.publishHealth('idle');
  }

  /** Wakes may run before a throttled browser timer, but share its deadline.
   * A new source receives its own grace even after a native reconnect error;
   * the previous generation's last frame cannot expire its replacement. */
  retireSilentSource(): void {
    if (this.source && Date.now() - Math.max(this.sourceOpenedAt, this.lastFrameAt ?? 0)
        >= Number(CONVERSATION_SYNC_STREAM_POLICY.reconnectGraceMs)) {
      this.closeSource();
    }
  }

  /** `snapshot` marks a cursor just minted by the snapshot this source follows:
   * its first connection replays that round trip without the catch-up budget.
   * Every other open resumes a retained cursor, whose missed changes the
   * server replays only while they cost less than this viewport's snapshot. */
  open(cursorSource?: 'snapshot'): void {
    if (this.host.closed || this.host.terminalStatus !== null
        || this.host.terminalContractError !== null || this.host.suspended || !this.host.shouldConnect
        || this.source || this.host.snapshotPromise || this.host.snapshotRequired) return;
    this.clearReconnectTimer();
    this.generation += 1;
    const sourceGeneration = this.generation;
    let source: ConversationEventSource;
    try {
      source = this.host.eventSourceFactory({
        conversationId: this.host.conversationId,
        after: this.host.cursorValue,
        windowBytes: conversationLoadBudget(this.host.snapshotViewport()).windowBytes,
        ...(cursorSource ? { cursorSource } : {}),
      });
    } catch (error) {
      this.retryCount += 1;
      this.protocolError(error);
      this.scheduleReconnect('event-source-setup-failed');
      throw error;
    }
    const scope = createLifecycleScope();
    this.source = source;
    this.sourceOpenedAt = Date.now();
    this.sourceScope = scope;
    scope.add(() => {
      source.onopen = null;
      source.onmessage = null;
      source.onerror = null;
      source.close();
    });

    const ingest = (message: MessageEvent<string>): void => {
      if (this.host.closed || sourceGeneration !== this.generation) return;
      const receivedAt = Date.now();
      let event: ConversationSyncEvent;
      try {
        event = decodeConversationSyncEvent(JSON.parse(message.data) as unknown);
      } catch (error) {
        this.protocolError(error);
        if (error instanceof ConversationSyncContractError) {
          this.haltForContractViolation(error);
          return;
        }
        void this.host.recover('invalid-stream-frame').catch(() => undefined);
        return;
      }
      try {
        this.ingest(event, message.lastEventId || '', receivedAt);
      } catch (error) {
        this.protocolError(error);
        if (error instanceof ConversationSyncContractError) {
          this.haltForContractViolation(error);
          return;
        }
        void this.host.recover('projection-ingestion-failed').catch(() => undefined);
      }
    };

    source.onopen = () => {
      if (sourceGeneration !== this.generation) return;
      this.publishHealth('connecting');
      // Opening a socket is not receipt of a valid frame. Neither repeated
      // opens nor errors may postpone the existing last-frame deadline.
      this.armSilenceTimer(false);
    };
    source.onmessage = ingest as (event: MessageEvent) => void;
    for (const name of CONVERSATION_STREAM_EVENT_NAMES) {
      scope.listen(source, name, ingest as EventListener);
    }
    scope.listen(source, 'suspend', () => {
      if (sourceGeneration !== this.generation) return;
      if (this.silenceTimer) {
        clearTimeout(this.silenceTimer);
        this.silenceTimer = null;
      }
    });
    scope.listen(source, 'resume', () => {
      if (sourceGeneration !== this.generation || this.host.closed || this.host.suspended) return;
      this.armSilenceTimer(true);
    });
    source.onerror = () => {
      if (this.host.closed || sourceGeneration !== this.generation) return;
      if (source.readyState === 2 /* EventSource.CLOSED */) {
        // Permanent 401/403/404/410 stream closure: stop polling forever and
        // publish truthful offline state instead of burning snapshot retries.
        const closeStatus = source.lastCloseStatus;
        const closeCode = source.lastCloseCode;
        if (closeStatus === 401 || closeStatus === 403 || closeStatus === 404 || closeStatus === 410
            || closeCode === 'not_found') {
          this.host.shouldConnect = false;
          const isNotFound = closeStatus === 404 || closeStatus === 410 || closeCode === 'not_found';
          if (isNotFound) {
            this.host.terminalStatus = closeStatus === 410 ? 410 : 404;
            this.host.snapshotRequired = false;
          }
          this.closeSource();
          this.clearReconnectTimer();
          this.publishHealth('offline', closeCode || `stream-closed-${closeStatus ?? this.host.terminalStatus}`);
          if (isNotFound) {
            notifyObserver('conversation-terminal-not-found', this.host.onTerminalNotFound,
              this.host.conversationId);
          }
          return;
        }
        // HTTP 204 and fatal transport refusals stop native retry permanently.
        // Repair the displayed authority before opening a replacement. Retain
        // backoff across successful snapshots so persistent refusal cannot
        // turn task wake hints into a read/reconnect storm.
        this.retryCount += 1;
        this.host.snapshotRequired = true;
        this.closeSource();
        this.scheduleReconnect('event-source-closed');
        return;
      }
      // Native EventSource resumes with Last-Event-ID. Brief transport flaps
      // remain "recovering" and do not poison the badge; the silence deadline
      // below promotes only a genuinely stalled pipe to degraded.
      this.retryCount += 1;
      this.publishHealth('recovering', 'event-source-error');
      this.armSilenceTimer(false);
    };
    this.publishHealth('connecting');
    if (sourceGeneration !== this.generation) return;
    this.armSilenceTimer(false);
    notifyObserver('conversation-stream-opened', this.host.onStreamOpened);
  }

  private ingest(
    event: ConversationSyncEvent,
    lastEventId: string,
    receivedAt: number,
  ): void {
    if (event.conversationId !== this.host.conversationId) {
      this.protocolError(new Error('Conversation stream identity mismatch'));
      void this.host.recover('identity-mismatch').catch(() => undefined);
      return;
    }
    const generation = this.generation;
    if (event.type === 'sync.heartbeat' && (event.cursor !== this.host.cursorValue
        || event.serverBootId !== this.host.serverBootId)) {
      // Liveness is not a projection acknowledgement. A skipped suffix or
      // restarted source cannot move the only recovery cursor past the Store.
      // Recover immediately once (normal server restart), then apply backoff
      // on consecutive mismatches so a persistent server bootId/cursor mismatch
      // cannot spin into an unbounded 0ms resync storm.
      const consecutive = this.heartbeatMismatchCount;
      this.heartbeatMismatchCount = consecutive + 1;
      if (consecutive === 0) {
        void this.host.recover('heartbeat-cursor-mismatch').catch(() => undefined);
      } else {
        this.retryCount += 1;
        this.host.snapshotRequired = true;
        this.closeSource();
        this.scheduleReconnect('heartbeat-cursor-mismatch');
      }
      return;
    }
    this.touchFrame(event.type !== 'sync.heartbeat');
    if (this.host.closed || generation !== this.generation) return;
    if (event.type === 'sync.heartbeat') {
      /* pushWithheld marks a WRITE-side wedge (authoritative pushes withheld
       * on storage retries) — distinct from the read-side degradation that
       * `degraded` alone has always meant. Both stall this conversation's
       * delivery, so both publish degraded; the reason tells them apart and,
       * because this frame arrived, keeps them off the network badge. */
      const wedged = event.pushWithheld === true;
      this.publishHealth(event.degraded || wedged ? 'degraded' : 'live',
        wedged ? SERVER_REPORTED_DEGRADATION.storageWriteWedged
          : event.degraded ? SERVER_REPORTED_DEGRADATION.storageRead : undefined, 'heartbeat');
      if (this.host.closed || generation !== this.generation) return;
      notifyObserver('conversation-push-withheld', this.host.onPushWithheld, wedged);
      return;
    }
    if (event.type === 'sync.reset_required') {
      void this.host.recover(event.reason).catch(() => undefined);
      return;
    }
    this.applyChange(event, lastEventId, receivedAt);
  }

  private applyChange(
    event: ConversationChange,
    lastEventId: string,
    receivedAt: number,
  ): void {
    const generation = this.generation;
    if (!lastEventId) {
      this.protocolError(new Error('Conversation change has no replay cursor'));
      void this.host.recover('missing-event-cursor').catch(() => undefined);
      return;
    }
    if (event.syncSeq <= this.host.sequence) return;
    if (event.syncSeq !== this.host.sequence + 1) {
      void this.host.recover('sequence-gap').catch(() => undefined);
      return;
    }
    const payload = record(event.payload);
    if (payload.requiresSnapshot === true || event.type === 'conversation.activity') {
      void this.host.recover('authoritative-refresh-required').catch(() => undefined);
      return;
    }
    let applied = true;
    if (event.type === 'attempt.event') {
      try {
        const attemptEvent = assertConversationSyncSchema<AttemptEvent>(
          'AttemptEvent', payload.event,
        );
        applied = this.host.onAttemptEvent(
          attemptEvent,
          receivedAt,
          Number(event.occurredAt || 0),
        );
        // Streamed progress patches only the live Turn; related Turns the
        // attempt announces (critic, virtual user) are Turn changes.
        const related = record(attemptEvent.payload).turns;
        if (applied && Array.isArray(related) && related.length) this.host.roundRevision++;
        if (this.host.closed || generation !== this.generation) return;
        const debugFrame = record(record(attemptEvent.payload).event);
        if (typeof debugFrame.type === 'string' && debugFrame.type) {
          notifyObserver('conversation-debug-frame', this.host.onDebugFrame,
            this.host.conversationId, debugFrame,
          );
        }
      } catch (error) {
        this.protocolError(error);
        if (error instanceof ConversationSyncContractError) {
          this.haltForContractViolation(error);
          return;
        }
        applied = false;
      }
    } else if (event.type === 'turn.upsert' || event.type === 'turn.patch'
        || event.type === 'turn.deleted') {
      let turnPatches: TurnProjectionChange[] = [];
      try {
        turnPatches = Array.isArray(payload.turnPatches)
          ? payload.turnPatches.map((change) =>
            assertConversationSyncSchema<TurnProjectionChange>(
              'TurnProjectionChange', change,
            ))
          : [];
        if (event.type === 'turn.patch' && turnPatches.length === 0) {
          throw new Error('Conversation turn.patch carries no projection patch');
        }
      } catch (error) {
        this.protocolError(error);
        if (error instanceof ConversationSyncContractError) {
          this.haltForContractViolation(error);
          return;
        }
        applied = false;
      }
      // Every Turn change, not only creation or deletion: a projection patch
      // can also delete Turns, and it overtakes a detached page read before it.
      if (applied) this.host.roundRevision++;
      if (applied) {
        applied = this.host.onTurnDelta({
          conversationRevision: Number(payload.conversationRevision || 0),
          turns: Array.isArray(payload.turns) ? payload.turns : [],
          turnPatches,
          attempts: Array.isArray(payload.attempts) ? payload.attempts : [],
          queueItemUpserts: Array.isArray(payload.queueItemUpserts)
            ? payload.queueItemUpserts : [],
          removedQueueIds: Array.isArray(payload.removedQueueIds)
            ? payload.removedQueueIds : [],
          deletedTurnIds: Array.isArray(payload.deletedTurnIds)
            ? payload.deletedTurnIds : [],
        });
      }
    }
    if (this.host.closed || generation !== this.generation) return;
    if (!applied) {
      void this.host.recover('projection-revision-gap').catch(() => undefined);
      return;
    }
    this.host.sequence = event.syncSeq;
    const nextRevision = Number(payload.conversationRevision || 0);
    if (Number.isSafeInteger(nextRevision) && nextRevision > this.host.conversationRevision) {
      this.host.conversationRevision = nextRevision;
    }
    this.host.cursorValue = lastEventId;
    this.host.settleHeadWaiters();
    this.publishHealth('live');
  }

  private touchFrame(announceLive: boolean): void {
    this.stalled = false;
    this.lastFrameAt = Date.now();
    this.retryCount = 0;
    this.heartbeatMismatchCount = 0;
    // Heartbeats publish their final live/degraded verdict once below. An
    // intermediate live callback duplicates Surface repair demand and can
    // momentarily erase a storage-wedge notice on every degraded heartbeat.
    if (announceLive) this.publishHealth('live');
    this.armSilenceTimer();
  }

  private armSilenceTimer(reset = true): void {
    if (!reset && this.silenceTimer) return;
    if (this.silenceTimer) clearTimeout(this.silenceTimer);
    this.silenceTimer = null;
    if (!this.source || this.host.closed || this.source.suspended) return;
    this.silenceTimer = setTimeout(() => {
      this.silenceTimer = null;
      if (this.host.closed || !this.host.shouldConnect) return;
      this.stalled = true;
      this.publishHealth('degraded', STREAM_STALL_REASON);
      this.retryCount += 1;
      this.closeSource();
      this.scheduleReconnect(STREAM_STALL_REASON);
    }, Number(CONVERSATION_SYNC_STREAM_POLICY.reconnectGraceMs));
  }

  haltForContractViolation(error: ConversationSyncContractError): void {
    this.host.terminalContractError = error;
    this.host.shouldConnect = false;
    this.closeSource();
    this.clearReconnectTimer();
    this.publishHealth('offline', 'contract-violation');
  }

  /** A failed snapshot is the whole projection, so it must retry even when
   * the caller requested no live stream (`hydrate(false)`). The stream-oriented
   * reconnect path deliberately refuses a coordinator without demand; reusing
   * it here left a failed cold open on `connecting` with no read scheduled. */
  scheduleSnapshotRetry(reason: string): void {
    if (this.host.closed || this.host.terminalStatus !== null
        || this.host.terminalContractError !== null || this.host.suspended || this.reconnectTimer) return;
    const backoff = conversationStreamRetryDelayMs(this.retryCount);
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      // Preserve the original demand: a snapshot-only hydration must not
      // start a live stream after it recovers.
      void this.host.hydrate(this.host.shouldConnect).catch(() => undefined);
    }, backoff);
    this.publishHealth('recovering', reason);
  }

  scheduleReconnect(reason: string, delay?: number): void {
    if (this.host.closed || this.host.terminalStatus !== null
        || this.host.terminalContractError !== null || this.host.suspended
        || !this.host.shouldConnect || this.reconnectTimer) return;
    const backoff = delay ?? conversationStreamRetryDelayMs(this.retryCount);
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      // Wakes and retries use the same snapshot barrier as explicit resume.
      // Failures are reported and scheduled by fetchSnapshot/open themselves.
      void this.host.resume().catch(() => undefined);
    }, backoff);
    // Claim before observers run: a synchronous invalidation must join this
    // timer, and pause/close must be able to cancel it immediately.
    this.publishHealth('recovering', reason);
  }

  clearReconnectTimer(): void {
    if (!this.reconnectTimer) return;
    clearTimeout(this.reconnectTimer);
    this.reconnectTimer = null;
  }

  closeSource(): void {
    this.generation += 1;
    const scope = this.sourceScope;
    this.sourceScope = null;
    this.source = null;
    scope?.destroy();
    if (this.silenceTimer) clearTimeout(this.silenceTimer);
    this.silenceTimer = null;
    this.host.settleHeadWaiters(true);
  }

  publishHealth(
    state: ConnectionHealth['state'], reason?: string, demand?: 'heartbeat',
  ): void {
    if (this.host.closed && state !== 'closed') return;
    this.hasPublishedHealth = true;
    const now = Date.now();
    // A stalled stream stays degraded through its reconnect until a valid
    // frame proves delivery again.
    const held = this.stalled && (state === 'connecting' || state === 'recovering');
    const health: ConnectionHealth = {
      state: held ? 'degraded' : state,
      transport: 'conversation-sse',
      observedAt: now,
      generation: this.generation,
      retryCount: this.retryCount,
      lastFrameAt: this.lastFrameAt,
      reason: held ? reason ?? STREAM_STALL_REASON : reason,
    };
    conversationConnectionHealth.set(this.host.conversationId, health);
    if (!this.host.closed || state === 'closed') {
      notifyObserver('conversation-health', this.host.onHealth, this.host.conversationId, health, demand);
    }
  }

  protocolError(cause: unknown): void {
    if (this.host.closed) return;
    const error = cause instanceof Error ? cause : new Error(String(cause));
    const revision = this.host.conversationRevision;
    if (this.protocolErrorRevision !== revision) {
      this.protocolErrorRevision = revision;
      this.seenProtocolErrors.clear();
    }
    const detail = error instanceof ConversationSyncContractError
      ? `${error.name}\u001f${error.schemaName}\u001f${error.violations.join('\u001f')}`
      : `${error.name}\u001f${error.message}`;
    const fingerprint = `${this.host.conversationId}\u001f${revision}\u001f${detail}`;
    if (this.seenProtocolErrors.has(fingerprint)) return;
    this.seenProtocolErrors.add(fingerprint);
    notifyObserver('conversation-protocol-error', this.host.onProtocolError, error);
  }
}
