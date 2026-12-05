/** Same-task join for identical project-coordination reads.
 *
 * Responsibility: callers that issue an identical read within one task share
 * one request, and each caller keeps its own cancellation. push.js hands every
 * project frame to the canvas and the sidebar surface in one synchronous loop,
 * so the reads both surfaces issue for that frame join. A microtask retires
 * each entry. A read issued in a later task, such as the read for a later
 * frame, therefore always starts a new request and never receives the
 * response to a request issued before it.
 * Entry: createSameTaskReadJoin, bound by the retained presence adapter.
 * Dependencies: queueMicrotask and AbortController only.
 * Joined callers receive the same result object, so consumers never mutate it.
 */
interface JoinedRead {
  shared: AbortController;
  callers: number;
  result: Promise<unknown>;
}

interface AbortSubscription {
  callers: Set<() => void>;
  abort: () => void;
}

export function createSameTaskReadJoin() {
  const inFlight = new Map<string, JoinedRead>();
  const subscriptions = new WeakMap<AbortSignal, AbortSubscription>();
  const subscribe = (signal: AbortSignal, leave: () => void) => {
    let subscription = subscriptions.get(signal);
    if (!subscription) {
      const callers = new Set<() => void>();
      const abort = () => {
        subscriptions.delete(signal);
        for (const caller of callers) caller();
        callers.clear();
      };
      subscription = { callers, abort };
      subscriptions.set(signal, subscription);
      signal.addEventListener('abort', abort, { once: true });
    }
    const { callers, abort } = subscription;
    callers.add(leave);
    return () => {
      if (!callers.delete(leave) || callers.size !== 0) return;
      subscriptions.delete(signal);
      signal.removeEventListener('abort', abort);
    };
  };
  const beginEpoch = () => {
    // A reconnect starts a new read generation. Requests from the old
    // generation may belong to a dead socket and must not be joined by a
    // synchronous reconnect callback before the join microtask retires.
    const reason = typeof DOMException === 'function'
      ? new DOMException('connection generation changed', 'AbortError')
      : new Error('connection generation changed');
    for (const entry of inFlight.values()) entry.shared.abort(reason);
    inFlight.clear();
  };
  /** `identity` names the endpoint and every argument except the signal. */
  const joinRead = function joinRead<T>(identity: readonly unknown[], signal: AbortSignal | undefined,
    read: (signal: AbortSignal) => Promise<T>, retainUntilSettled = false): Promise<T> {
    // A departed caller cannot start or join a flight, nor abort one owned
    // by another live caller.
    if (signal?.aborted) return Promise.reject(signal.reason);
    const key = JSON.stringify(identity);
    let entry = inFlight.get(key);
    if (!entry) {
      const shared = new AbortController();
      const created: JoinedRead = { shared, callers: 0, result: Promise.resolve(read(shared.signal)) };
      inFlight.set(key, created);
      if (retainUntilSettled) {
        // A reconnect recovery is one request set for every surface until it
        // settles; a real later frame starts a new generation above.
        const retire = () => { if (inFlight.get(key) === created) inFlight.delete(key); };
        void created.result.then(retire, retire);
      } else {
        queueMicrotask(() => { if (inFlight.get(key) === created) inFlight.delete(key); });
      }
      entry = created;
    }
    const joined = entry;
    joined.callers++;
    if (!signal) return joined.result as Promise<T>;
    return new Promise<T>((resolve, reject) => {
      const leave = () => {
        reject(signal.reason);
        if (--joined.callers > 0) return;
        // A request every caller has left is never joined again, even within this task.
        if (inFlight.get(key) === joined) inFlight.delete(key);
        joined.shared.abort(signal.reason);
      };
      const unsubscribe = signal.aborted ? undefined : subscribe(signal, leave);
      if (!unsubscribe) leave();
      joined.result.then(value => {
        unsubscribe?.(); resolve(value as T);
      }, (error: unknown) => {
        unsubscribe?.(); reject(error);
      });
    });
  } as (<T>(identity: readonly unknown[], signal: AbortSignal | undefined,
    read: (signal: AbortSignal) => Promise<T>, retainUntilSettled?: boolean) => Promise<T>) & { beginEpoch: () => void };
  joinRead.beginEpoch = beginEpoch;
  return joinRead;
}
