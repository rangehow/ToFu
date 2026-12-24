/** One ordered, replayable SSE owner for a turn-native conversation. */

import {
  ConversationSyncContractError,
  type AttemptEvent,
  type ConnectionHealth,
  type ConversationRoundDirectory,
  type ConversationSyncApi,
  type ConversationSyncSnapshot,
  type ConversationTurnPage,
  type TurnRecord,
} from '../api/conversation-sync.generated';
import {
  materializeSnapshotReferences,
} from '../conversation/domain/tool-segment-references';
import { isTransientApiFailure } from '../api/errors';
import { conversationConnectionHealth } from './connection-health';
import type { ConversationEventSourceFactory } from './conversation-event-multiplexer';
import { notifyObserver } from './observer';
import {
  conversationLoadBudget, type ConversationSnapshotViewport,
} from './conversation-load-budget';
import {
  ConversationSyncHistoryController,
  SNAPSHOT_FETCH_TIMEOUT_MS,
  terminalNotFoundError,
  type JsonRecord,
} from './conversation-sync-history';
import { ConversationSyncStreamController } from './conversation-sync-stream';

export interface ConversationSyncCoordinatorOptions {
  conversationId: string;

  snapshotViewport?(): ConversationSnapshotViewport;
  api: ConversationSyncApi;
  onSnapshot(snapshot: ConversationSyncSnapshot & { authoritativeFull: true }): void;
  /** Publishes one sequence-checked history page synchronously. */
  onTurnPage?(page: ConversationTurnPage, mode?: 'continuous' | 'detached'): void;
  onAttemptEvent(
    event: AttemptEvent,
    receivedAt: number,
    serverPublishedAt: number,
  ): boolean;
  /** Diagnostic evidence frame (messages_snapshot, tool_compacted) carried
   * inside its durable attempt event (server: turn_lifecycle
   * _DEBUG_EVIDENCE_EVENTS). Never mutates turn state; delivered on live
   * push AND on replay so the debug panel can rebuild either way. */
  onDebugFrame?(conversationId: string, frame: JsonRecord): void;
  onTurnDelta(delta: JsonRecord): boolean;
  onProtocolError?(error: Error): void;
  /** A heartbeat may request repair without an accompanying canonical change.
   * Ordered changes already carry their own Store/Surface demand. */
  onHealth?(conversationId: string, health: ConnectionHealth, demand?: 'heartbeat'): void;
  /* Server-stamped delivery-wedge signal (sync heartbeat/snapshot
   * `pushWithheld`): the live task's authoritative frames are withheld on a
   * storage-write wedge. Rides read-side frames because withheld frames can
   * never carry it. */
  onPushWithheld?(withheld: boolean): void;
  /** A new source now carries this replica's replay head, so reads fenced to
   * that head (such as re-reading Turns retained below a tail window) can run.
   * Best-effort: the owner must tolerate the source closing again. */
  onStreamOpened?(): void;
  /** Invoked once when the server definitively reports this conversation as 404/410 not found. */
  onTerminalNotFound?(conversationId: string): void;
  /** This conversation's ordered replay; the page shares one response. */
  eventSourceFactory: ConversationEventSourceFactory;
}

export interface ConversationSyncConnection {
  close(): void;
  readonly cursor: string;
}

/**
 * Owns snapshot/cursor/SSE/recovery for exactly one conversation.
 * Push and BroadcastChannel callers may only call `invalidate`; projections
 * enter the store through this stream (or its authoritative reset snapshot).
 */
let roundDirectoryScope = 0;

export class ConversationSyncCoordinator implements ConversationSyncConnection {
  private readonly options: ConversationSyncCoordinatorOptions;
  private snapshotPromise: Promise<ConversationSyncSnapshot> | null = null;
  // A reset is an obligation to replace the projection, not a cursor ACK.
  // Keep this barrier across read failures, transport wakes and suspension.
  private snapshotRequired = true;
  private readonly reads = new AbortController();
  private closed = false;
  private terminalStatus: number | null = null;
  private terminalContractError: ConversationSyncContractError | null = null;
  private shouldConnect = false;
  private suspended = false;
  private conversationRevision = 0;
  private sequence = 0;
  private cursorValue = '';
  private serverBootId = '';
  private roundRevision = 0;
  private readonly roundScope = ++roundDirectoryScope;
  private roundOwner = 0;
  private readonly history: ConversationSyncHistoryController;
  private readonly stream: ConversationSyncStreamController;

  get hasRoundDirectoryOwner(): boolean { return this.roundOwner > 0; }
  get roundDirectoryRevision(): string { return `${this.roundScope}:${this.roundOwner}:${this.roundRevision}`; }

  constructor(options: ConversationSyncCoordinatorOptions) {
    if (!options.conversationId) throw new Error('Conversation sync requires an id');
    this.options = options;
    const coordinator = this;
    this.history = new ConversationSyncHistoryController({
      get conversationId() { return options.conversationId; },
      get api() { return options.api; },
      get reads() { return coordinator.reads; },
      get closed() { return coordinator.closed; },
      get terminalStatus() { return coordinator.terminalStatus; },
      get snapshotRequired() { return coordinator.snapshotRequired; },
      get cursorValue() { return coordinator.cursorValue; },
      get sequence() { return coordinator.sequence; },
      get roundOwner() { return coordinator.roundOwner; },
      get roundDirectoryRevision() { return coordinator.roundDirectoryRevision; },
      get snapshotPromise() { return coordinator.snapshotPromise; },
      get connected() { return coordinator.stream.connected; },
      snapshotViewport: () => options.snapshotViewport?.(),
      onTurnPage: (page, mode) => options.onTurnPage?.(page, mode),
      hydrate: connect => coordinator.hydrate(connect),
      protocolError: cause => coordinator.stream.protocolError(cause),
    });
    this.stream = new ConversationSyncStreamController({
      get conversationId() { return options.conversationId; },
      get closed() { return coordinator.closed; },
      get terminalStatus() { return coordinator.terminalStatus; },
      set terminalStatus(value) { coordinator.terminalStatus = value; },
      get terminalContractError() { return coordinator.terminalContractError; },
      set terminalContractError(value) { coordinator.terminalContractError = value; },
      get shouldConnect() { return coordinator.shouldConnect; },
      set shouldConnect(value) { coordinator.shouldConnect = value; },
      get suspended() { return coordinator.suspended; },
      get snapshotRequired() { return coordinator.snapshotRequired; },
      set snapshotRequired(value) { coordinator.snapshotRequired = value; },
      get snapshotPromise() { return coordinator.snapshotPromise; },
      get conversationRevision() { return coordinator.conversationRevision; },
      set conversationRevision(value) { coordinator.conversationRevision = value; },
      get sequence() { return coordinator.sequence; },
      set sequence(value) { coordinator.sequence = value; },
      get cursorValue() { return coordinator.cursorValue; },
      set cursorValue(value) { coordinator.cursorValue = value; },
      get serverBootId() { return coordinator.serverBootId; },
      get roundRevision() { return coordinator.roundRevision; },
      set roundRevision(value) { coordinator.roundRevision = value; },
      snapshotViewport: () => options.snapshotViewport?.(),
      get eventSourceFactory() { return options.eventSourceFactory; },
      onAttemptEvent: (event, receivedAt, serverPublishedAt) =>
        options.onAttemptEvent(event, receivedAt, serverPublishedAt),
      get onDebugFrame() { return options.onDebugFrame; },
      onTurnDelta: delta => options.onTurnDelta(delta),
      get onProtocolError() { return options.onProtocolError; },
      get onHealth() { return options.onHealth; },
      get onPushWithheld() { return options.onPushWithheld; },
      get onStreamOpened() { return options.onStreamOpened; },
      get onTerminalNotFound() { return options.onTerminalNotFound; },
      resume: () => coordinator.resume(),
      hydrate: connect => coordinator.hydrate(connect),
      recover: reason => coordinator.recover(reason),
      settleHeadWaiters: streamLost => coordinator.history.settleHeadWaiters(streamLost),
    });
  }

  /** Announce idle only after the owning runtime has published this instance. */
  announceInitialHealth(): void {
    this.stream.announceInitialHealth();
  }

  get cursor(): string {
    return this.cursorValue;
  }

  get connected(): boolean {
    return this.stream.connected;
  }

  get isTerminal(): boolean {
    return this.terminalStatus !== null || this.terminalContractError !== null;
  }

  get hasInFlightWork(): boolean {
    return Boolean(this.snapshotPromise || this.history.hasInFlightWork);
  }

  get hasActiveSubscription(): boolean {
    return Boolean(this.shouldConnect || this.stream.connected || this.stream.hasReconnectTimer);
  }

  /** Release transport capacity while retaining demand, projection and cursor. */
  setSuspended(suspended: boolean): void {
    if (this.closed || this.suspended === suspended) return;
    this.suspended = suspended;
    if (suspended) {
      const wasConnected = this.stream.connected;
      const wasStalled = this.stream.isStalled;
      this.stream.clearStalled();
      this.stream.closeSource();
      this.stream.clearReconnectTimer();
      if (wasConnected || wasStalled) this.stream.publishHealth('idle', 'transport-suspended');
    } else if (this.shouldConnect && !this.isTerminal) {
      // The shared read/open path already reports and schedules failures.
      void this.resume().catch(() => undefined);
    }
  }

  async resume(): Promise<void> {
    if (this.closed || this.isTerminal) return;
    this.shouldConnect = true;
    if (this.suspended || this.stream.hasReconnectTimer) return;
    if (this.snapshotRequired || !this.cursorValue) {
      await this.hydrate(true);
      return;
    }
    this.stream.open();
  }

  /**
   * Resume after a browser/network wake without crossing the snapshot boundary.
   * A healthy source is retained; a stale or missing source reopens from the
   * last durable cursor. The server remains responsible for proving cursor
   * expiry with sync.reset_required, which then performs one recovery snapshot.
   * The same reset re-anchors a cursor whose missed changes would cost more
   * than one snapshot of this viewport's window.
   */
  async wake(): Promise<void> {
    if (this.closed || this.isTerminal) return;
    this.shouldConnect = true;
    if (this.suspended) return;
    this.stream.retireSilentSource();
    await this.resume();
  }

  async hydrate(
    connect = true,
    options?: { explicit?: boolean },
  ): Promise<ConversationSyncSnapshot> {
    if (this.terminalStatus !== null) throw terminalNotFoundError(this.terminalStatus);
    const explicit = options?.explicit === true;
    if (this.terminalContractError !== null && !explicit) throw this.terminalContractError;
    if (explicit) this.terminalContractError = null;
    this.shouldConnect = this.shouldConnect || connect;
    const snapshot = await this.fetchSnapshot('hydrate', explicit);
    if (this.shouldConnect) this.stream.open('snapshot');
    return snapshot;
  }

  /** Complete projection for an explicit edit; shares owned read cancellation. */
  loadCompleteTurn(turnId: string): Promise<TurnRecord> {
    return this.history.loadCompleteTurn(turnId);
  }

  async recover(reason = 'snapshot-recovery'): Promise<ConversationSyncSnapshot> {
    if (this.terminalStatus !== null) throw terminalNotFoundError(this.terminalStatus);
    this.terminalContractError = null;
    this.shouldConnect = true;
    const snapshot = await this.fetchSnapshot(reason, true);
    this.stream.open('snapshot');
    return snapshot;
  }

  loadTurnPage(
    laneId: string,
    beforeOrdinal?: number,
    limit = 64,
    mode: 'continuous' | 'detached' = 'continuous',
  ): Promise<ConversationTurnPage> {
    return this.history.loadTurnPage(laneId, beforeOrdinal, limit, mode);
  }

  loadRoundDirectory(
    laneId: string, offset = 0, limit = 50, anchorTurnId?: string,
  ): Promise<ConversationRoundDirectory> {
    return this.history.loadRoundDirectory(laneId, offset, limit, anchorTurnId);
  }

  invalidate(_cursorHint?: string): void {
    if (this.closed || this.isTerminal || this.suspended || !this.shouldConnect) return;
    this.stream.retireSilentSource();
    if (!this.stream.connected) this.stream.scheduleReconnect('invalidation-wakeup', 0);
  }

  pause(): void {
    this.shouldConnect = false;
    this.stream.clearStalled();
    this.stream.resetHeartbeatMismatch();
    this.stream.closeSource();
    this.stream.clearReconnectTimer();
    if (!this.closed && !this.isTerminal) this.stream.publishHealth('idle');
  }

  close(): void {
    if (this.closed) return;
    this.closed = true;
    this.shouldConnect = false;
    this.stream.resetHeartbeatMismatch();
    this.stream.closeSource();
    this.stream.clearReconnectTimer();
    this.reads.abort();
    this.stream.publishHealth('closed');
    conversationConnectionHealth.clear(this.options.conversationId);
  }

  private async fetchSnapshot(
    reason: string,
    clearReconnectTimer: boolean,
  ): Promise<ConversationSyncSnapshot> {
    if (this.closed) throw new Error('Conversation sync coordinator is closed');
    if (this.terminalStatus !== null) throw terminalNotFoundError(this.terminalStatus);
    if (this.snapshotPromise) return this.snapshotPromise;
    this.snapshotRequired = true;
    // Preserve an active backoff timer on passive `hydrate` calls so repeated
    // callers cannot wipe out backoff; only explicit retry/recover or success clears it.
    if (clearReconnectTimer) this.stream.clearReconnectTimer();
    let startSnapshot!: () => void;
    // A snapshot captures an earlier replay head than events arriving while
    // its request is in flight. Fence that generation before the read, then
    // resume from the snapshot cursor; never roll an active projection back.
    this.stream.closeSource();
    const operation = new Promise<ConversationSyncSnapshot>((resolve, reject) => {
      startSnapshot = () => {
        try {
          // A retry is not a fresh connection. Publishing "connecting" again
          // after a failed read told the shell the read was still in progress
          // and hid the Surface's recovery notice forever.
          this.stream.publishHealth(
            this.stream.currentRetryCount > 0 || reason !== 'hydrate'
              ? 'recovering' : 'connecting',
            reason,
          );
          if (this.closed) throw new Error('Conversation sync coordinator is closed');
          const request = this.options.api.snapshot(
            this.options.conversationId,
            {
              timeout: SNAPSHOT_FETCH_TIMEOUT_MS,
              signal: this.reads.signal,
              query: conversationLoadBudget(this.options.snapshotViewport?.()),
            },
          )
            .then((wireSnapshot) => {
              if (this.closed) throw new Error('Conversation sync coordinator is closed');
              const snapshot = materializeSnapshotReferences(wireSnapshot);
              if (snapshot.conversationId !== this.options.conversationId) {
                throw new Error('Conversation snapshot identity mismatch');
              }
              // Ingestion is required, unlike health/debug observers. Never
              // acknowledge a read whose projection was rejected by its owner.
              this.options.onSnapshot({ ...snapshot, authoritativeFull: true });
              if (this.closed) throw new Error('Conversation sync coordinator is closed');
              this.conversationRevision = snapshot.conversationRevision;
              this.sequence = snapshot.syncSeq;
              this.cursorValue = snapshot.cursor;
              this.serverBootId = snapshot.serverBootId;
              this.snapshotRequired = false;
              this.terminalContractError = null;
              this.stream.clearReconnectTimer();
              // Generated clients validate scope. Keep legacy injected snapshot
              // ports usable, but never admit their unscoped rank navigation.
              this.roundOwner = Number(snapshot.scope?.ownerId || 0);
              if (!Number.isSafeInteger(this.roundOwner) || this.roundOwner <= 0) this.roundOwner = 0;
              this.roundRevision++;
              this.history.settleHeadWaiters();
              notifyObserver('conversation-push-withheld', this.options.onPushWithheld,
                snapshot.pushWithheld === true);
              if (this.closed) return snapshot;
              // A successful read repairs state, but does not prove that the
              // stream can open. Only a valid stream frame resets backoff.
              if (this.shouldConnect && !this.suspended) this.stream.publishHealth('connecting');
              else this.stream.publishHealth('idle');
              return snapshot;
            });
          void request.then(resolve, reject);
        } catch (cause) {
          reject(cause);
        }
      };
    });
    const flight = operation.catch((cause: unknown) => {
      if (!this.closed) {
        this.stream.incrementRetryCount();
        this.stream.protocolError(cause);
        if (cause instanceof ConversationSyncContractError) {
          this.stream.haltForContractViolation(cause);
        } else {
          const status = cause && typeof cause === 'object' && 'status' in cause
            ? Number((cause as { status?: unknown }).status)
            : 0;
          const definitiveRejection = status === 401 || status === 403 || status === 404 || status === 410 || status === 500;
          if (definitiveRejection && !isTransientApiFailure(cause)) {
            this.shouldConnect = false;
            this.stream.clearReconnectTimer();
            const isNotFound = status === 404 || status === 410;
            if (isNotFound) {
              this.terminalStatus = status;
              this.snapshotRequired = false;
            }
            this.stream.publishHealth('offline', `http-${status}`);
            if (isNotFound) {
              notifyObserver('conversation-terminal-not-found', this.options.onTerminalNotFound,
                this.options.conversationId);
            }
          } else {
            this.stream.scheduleSnapshotRetry(reason);
          }
        }
      }
      throw cause;
    }).finally(() => { this.snapshotPromise = null; });
    // Claim the flight before publishing health. Health observers may render
    // synchronously and re-enter hydrate/resume; they must join this request.
    this.snapshotPromise = flight;
    startSnapshot();
    return flight;
  }
}
