/** History page/head errors, stale-head helpers, and turn-page / round-directory loaders for ConversationSyncCoordinator. */
import type {
  ConversationRoundDirectory,
  ConversationSyncApi,
  ConversationSyncSnapshot,
  ConversationTurnPage,
  TurnRecord,
} from '../api/conversation-sync.generated';
import {
  materializeSnapshotReferences,
} from '../conversation/domain/tool-segment-references';
import {
  conversationLoadBudget, nextHistoryPageBytes, type ConversationSnapshotViewport,
} from './conversation-load-budget';

export type JsonRecord = Record<string, unknown>;

/* Hard ceiling for one snapshot read. The typed transport only enforces a
 * timeout when one is declared, and an unbounded stalled GET never settles:
 * fetchSnapshot coalesces callers into `snapshotPromise` and the turn
 * runtime coalesces hydrations into one lane, so a single wedged read kept
 * every current and future hydrate pending until the page was reloaded —
 * the composer send lock then stayed latched and Enter/Send silently did
 * nothing. A bounded read rejects instead, clearing both flights so the
 * next hydrate retries against a healthy connection. 30s is far above a
 * healthy tail-window snapshot yet far below any user tolerating a dead
 * composer. */
export const SNAPSHOT_FETCH_TIMEOUT_MS = 30_000;

/* `turnPage` reads against this replica's applied replay head. A streaming
 * reply commits an attempt event every few hundred milliseconds and this
 * replica trails the server by the stream latency, so the server answers at
 * the newest head that is not older than ours (`syncSeq` names it). A page
 * read ahead of the replica publishes when the live stream applies exactly
 * that head, so it never runs ahead of replay. Streamed attempt events patch
 * only the live Turn, never older Turns or lane membership: only a Turn
 * change or snapshot (`roundRevision`) applied after the page's head
 * overtakes it. A 409 (`history_page_stale`, carrying the server head) is
 * left for a head that kept moving through the server's bounded re-reads or
 * that this replica is ahead of. A head the live stream is about to deliver
 * is awaited and the read repeated, with no snapshot: a repair snapshot also
 * replaces every loaded history page, including the one a jump is hydrating.
 * Only a head the stream cannot deliver (paused, wedged, unreported) is
 * repaired from one authoritative snapshot; a wedged stream is exactly the
 * case that never self-healed. Both budgets are bounded: a racing head
 * converges, a broken one never. */
export const HISTORY_HEAD_REPAIR_ATTEMPTS = 3;
export const HISTORY_HEAD_CATCH_UP_ATTEMPTS = 8;
export const HISTORY_HEAD_CATCH_UP_MS = 2_000;

export function record(value: unknown): JsonRecord {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? value as JsonRecord : {};
}

/** A Turn change or snapshot reached the replica after the page's head. */
export class HistoryPageOvertaken extends Error {
  constructor() { super('Conversation history page is stale'); }
}

/** The live stream did not apply the head a page was read at in time. */
export class HistoryHeadUndelivered extends Error {
  constructor() { super('Conversation history page is ahead of the replay stream'); }
}

export function historyPageIsStale(cause: unknown): boolean {
  return Boolean(cause && typeof cause === 'object'
    && (cause as { status?: unknown }).status === 409);
}

export function staleHistoryHead(cause: unknown): number {
  const head = Number(record(record(cause).body).currentSyncSeq);
  return Number.isSafeInteger(head) && head > 0 ? head : 0;
}

export function terminalNotFoundError(status: number): Error & { status: number; code: string } {
  return Object.assign(
    new Error(`Conversation is permanently unavailable (HTTP ${status})`),
    { status, code: 'not_found' },
  );
}

export interface ConversationSyncHistoryHost {
  readonly conversationId: string;
  readonly api: ConversationSyncApi;
  readonly reads: AbortController;
  readonly closed: boolean;
  readonly terminalStatus: number | null;
  readonly snapshotRequired: boolean;
  readonly cursorValue: string;
  readonly sequence: number;
  readonly roundOwner: number;
  readonly roundDirectoryRevision: string;
  readonly snapshotPromise: Promise<ConversationSyncSnapshot> | null;
  readonly connected: boolean;
  snapshotViewport(): ConversationSnapshotViewport | undefined;
  onTurnPage(page: ConversationTurnPage, mode: 'continuous' | 'detached'): void;
  hydrate(connect: boolean): Promise<ConversationSyncSnapshot>;
  protocolError(cause: unknown): void;
}

/** Owns sequence-fenced turn-page flights, complete-turn reads, round-directory reads, and head waiters. */
export class ConversationSyncHistoryController {
  private readonly host: ConversationSyncHistoryHost;
  private readonly turnPageFlights = new Map<'continuous' | 'detached', {
    key: string;
    promise: Promise<ConversationTurnPage>;
  }>();
  private activeReadCount = 0;
  // History reads awaiting a head the live stream reports; one per read flight.
  private readonly headWaiters = new Set<{ sequence: number; settle(reached: boolean): void }>();
  /* Byte budget for the continuous page that chains from the last published
   * one; any other read starts from the viewport budget. */
  private historyChain: { laneId: string; beforeOrdinal: number | null; windowBytes: number } | null = null;

  constructor(host: ConversationSyncHistoryHost) {
    this.host = host;
  }

  get hasInFlightWork(): boolean {
    return Boolean(
      this.turnPageFlights.size > 0
      || this.headWaiters.size > 0
      || this.activeReadCount > 0,
    );
  }

  /** Complete projection for an explicit edit; shares owned read cancellation. */
  async loadCompleteTurn(turnId: string): Promise<TurnRecord> {
    if (this.host.closed) throw new DOMException('Conversation was disposed during Turn read.', 'AbortError');
    if (this.host.terminalStatus !== null) throw terminalNotFoundError(this.host.terminalStatus);
    this.activeReadCount += 1;
    try {
      const response = await this.host.api.turn(this.host.conversationId, turnId, {
        timeout: SNAPSHOT_FETCH_TIMEOUT_MS, signal: this.host.reads.signal,
      });
      if (this.host.closed) throw new DOMException('Conversation was disposed during Turn read.', 'AbortError');
      if (response.turn.conversationId !== this.host.conversationId || response.turn.turnId !== turnId) {
        throw new Error('Turn read identity is mismatched.');
      }
      return response.turn;
    } finally {
      this.activeReadCount -= 1;
    }
  }

  /**
   * Fetch one older lane page read at a head not older than the locally
   * applied one. Equal callers share one request. A different overlapping
   * page of the same mode is rejected so user input cannot grow a hidden
   * request queue; the continuous window and detached jumps hold one slot
   * each, so a jump never fails against the Surface's own history read.
   * Publication stays inside the fence check's synchronous turn: no
   * stream/snapshot microtask can advance local authority between validation
   * and Store ingestion.
   */
  async loadTurnPage(
    laneId: string,
    beforeOrdinal?: number,
    limit = 64,
    mode: 'continuous' | 'detached' = 'continuous',
  ): Promise<ConversationTurnPage> {
    if (this.host.closed) throw new Error('Conversation sync coordinator is closed');
    if (this.host.terminalStatus !== null) throw terminalNotFoundError(this.host.terminalStatus);
    if (this.host.snapshotRequired || !this.host.cursorValue) {
      throw new Error('Conversation history requires an authoritative snapshot');
    }
    const normalizedLaneId = laneId.trim();
    if (!normalizedLaneId) throw new Error('Conversation history requires a lane');
    if (beforeOrdinal !== undefined
        && (!Number.isSafeInteger(beforeOrdinal) || beforeOrdinal < 0)) {
      throw new Error('Conversation history has an invalid before ordinal');
    }
    if (!Number.isSafeInteger(limit) || limit < 1 || limit > 256) {
      throw new Error('Conversation history has an invalid page limit');
    }
    const key = `${normalizedLaneId}:${beforeOrdinal ?? 'head'}:${limit}:${mode}`;
    const inFlight = this.turnPageFlights.get(mode);
    if (inFlight) {
      if (inFlight.key === key) return inFlight.promise;
      throw new Error('A different conversation history page is already loading');
    }
    const request = this.readHistory(
      () => this.readTurnPage(normalizedLaneId, beforeOrdinal, limit, mode),
    ).catch((cause: unknown) => {
      this.host.protocolError(cause);
      throw cause;
    });
    const flight = request.finally(() => { this.turnPageFlights.delete(mode); });
    this.turnPageFlights.set(mode, { key, promise: flight });
    return flight;
  }

  private readTurnPage(
    laneId: string,
    beforeOrdinal: number | undefined,
    limit: number,
    mode: 'continuous' | 'detached',
  ): Promise<ConversationTurnPage> {
    const expectedSequence = this.host.sequence;
    // The server answers only a page of the lineage this cursor names; a page
    // of any other is refused without a head and repaired from a snapshot.
    const cursor = this.host.cursorValue;
    const ranks = this.host.roundDirectoryRevision;
    const viewportBytes = conversationLoadBudget(this.host.snapshotViewport()).windowBytes;
    const chain = this.historyChain;
    const windowBytes = mode === 'continuous' && chain?.laneId === laneId
        && chain.beforeOrdinal === (beforeOrdinal ?? null)
      ? Math.max(viewportBytes, chain.windowBytes) : viewportBytes;
    /* Same wedged-flight guard as fetchSnapshot: an unbounded stalled page
     * read kept its flight slot forever, rejecting every later page with
     * "already loading" until reload. */
    return this.host.api.turnPage(
      this.host.conversationId,
      laneId,
      expectedSequence,
      beforeOrdinal,
      limit,
      { timeout: SNAPSHOT_FETCH_TIMEOUT_MS, signal: this.host.reads.signal, query: { windowBytes, cursor } },
    ).then(async (wirePage) => {
      if (this.host.closed) throw new Error('Conversation sync coordinator is closed');
      const page = materializeSnapshotReferences(wirePage);
      if (page.conversationId !== this.host.conversationId
          || page.laneId !== laneId) {
        throw new Error('Conversation history page identity mismatch');
      }
      if (page.syncSeq < expectedSequence
          || (beforeOrdinal !== undefined && page.beforeOrdinal !== beforeOrdinal)) {
        throw new Error('Conversation history page is stale');
      }
      /* The page reflects every Turn change up to its head. A page read ahead
       * of this replica is fenced when the stream applies exactly that head,
       * so a continuous page never moves the lane window or conversation
       * revision ahead of deltas still in flight; one this replica already
       * reached is fenced where its read began. */
      const fence = page.syncSeq > this.host.sequence
        ? await this.awaitExactHead(page.syncSeq) : ranks;
      if (this.host.closed) throw new Error('Conversation sync coordinator is closed');
      if (fence === null) throw new HistoryHeadUndelivered();
      if (this.host.roundDirectoryRevision !== fence) throw new HistoryPageOvertaken();
      this.host.onTurnPage(page, mode);
      if (mode === 'continuous') {
        this.historyChain = {
          laneId,
          beforeOrdinal: page.nextBeforeOrdinal ?? null,
          windowBytes: nextHistoryPageBytes(viewportBytes, {
            windowBytes, turns: page.turns.length, limit, hasMore: page.hasMore,
          }),
        };
      }
      return page;
    });
  }

  private async readHistory(
    read: () => Promise<ConversationTurnPage>,
  ): Promise<ConversationTurnPage> {
    for (let repairs = 1, catchUps = 0; ;) {
      try {
        return await read();
      } catch (cause) {
        const overtaken = cause instanceof HistoryPageOvertaken;
        const undelivered = cause instanceof HistoryHeadUndelivered;
        if (this.host.closed || !(overtaken || undelivered || historyPageIsStale(cause))) throw cause;
        // An undelivered page head was already awaited for the whole window.
        const head = overtaken ? this.host.sequence : undelivered ? 0 : staleHistoryHead(cause);
        if (head > 0 && catchUps < HISTORY_HEAD_CATCH_UP_ATTEMPTS
            && await this.awaitAppliedHead(head)) {
          catchUps += 1;
        } else {
          if (repairs >= HISTORY_HEAD_REPAIR_ATTEMPTS) throw cause;
          repairs += 1;
          await this.host.hydrate(false);
        }
        if (this.host.closed) throw cause;
      }
    }
  }

  /** Whether this replica applies `sequence` through its live stream in time. */
  private awaitAppliedHead(sequence: number): Promise<boolean> {
    if (this.host.sequence >= sequence) return Promise.resolve(true);
    return this.awaitHead(sequence, reached => reached);
  }

  /** The round revision at the moment the live stream applies exactly
   * `sequence`, read before any later frame can apply; null when the stream
   * does not apply exactly that head in time. */
  private awaitExactHead(sequence: number): Promise<string | null> {
    return this.awaitHead(sequence, reached =>
      reached && this.host.sequence === sequence ? this.host.roundDirectoryRevision : null);
  }

  private awaitHead<T>(sequence: number, observe: (reached: boolean) => T): Promise<T> {
    if (this.host.closed || !this.host.connected) return Promise.resolve(observe(false));
    return new Promise((resolve) => {
      const waiter = {
        sequence,
        settle: (reached: boolean) => {
          clearTimeout(timer);
          this.headWaiters.delete(waiter);
          resolve(observe(reached));
        },
      };
      const timer = setTimeout(() => waiter.settle(false), HISTORY_HEAD_CATCH_UP_MS);
      this.headWaiters.add(waiter);
    });
  }

  settleHeadWaiters(streamLost = false): void {
    for (const waiter of [...this.headWaiters]) {
      if (this.host.sequence >= waiter.sequence) waiter.settle(true);
      else if (streamLost || this.host.closed) waiter.settle(false);
    }
  }

  /**
   * Exact input ranks for the reader. Ranks can change only with
   * `roundRevision` (every Turn change or replacement snapshot), while the
   * replay head also advances on every streamed attempt event, faster than
   * one read's round trip. The server therefore answers at the newest head
   * not older than ours, and a page stays current until a Turn change is
   * applied here; one it already includes reaches this replica through the
   * stream, and the reader's key change re-reads its view.
   */
  async loadRoundDirectory(
    laneId: string, offset = 0, limit = 50, anchorTurnId?: string,
  ): Promise<ConversationRoundDirectory> {
    if (this.host.terminalStatus !== null) throw terminalNotFoundError(this.host.terminalStatus);
    this.activeReadCount += 1;
    try {
      // A replacement in flight answers the reader once applied; its failure
      // leaves the barrier below to report.
      if (this.host.snapshotPromise) await this.host.snapshotPromise.catch(() => undefined);
      if (this.host.terminalStatus !== null) throw terminalNotFoundError(this.host.terminalStatus);
      if (this.host.closed || this.host.snapshotRequired || !this.host.cursorValue || !this.host.roundOwner) {
        throw new Error('Round directory requires an active snapshot with owner scope');
      }
      const expected = this.host.sequence;
      const revision = this.host.roundDirectoryRevision;
      const owner = this.host.roundOwner;
      const page = await this.host.api.roundDirectory(
        this.host.conversationId, laneId, expected, offset, limit, anchorTurnId,
        { timeout: SNAPSHOT_FETCH_TIMEOUT_MS, signal: this.host.reads.signal },
      );
      if (this.host.closed || this.host.roundDirectoryRevision !== revision || page.ownerId !== owner
          || page.stale || page.syncSeq < expected
          || page.conversationId !== this.host.conversationId || page.laneId !== laneId
          || page.offset !== offset) throw new Error('Round directory is stale or mismatched');
      return page;
    } finally {
      this.activeReadCount -= 1;
    }
  }
}
