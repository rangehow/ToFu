/**
 * Paper Studio task transport facade delegating to the single canonical
 * push-first task transport in `core/task-event-transport.ts`.
 */
import {
  attachTaskPush,
  detachTaskPush,
  ingestTaskEvent,
  ingestTaskReplayPage,
  isTaskPushConnected,
  isTaskTerminalEvent,
  observePushFirstTask,
  type PushFirstTaskObserverOptions,
  type TaskPushOptions,
  type TaskPushState,
  type TaskReplayIngestResult,
  type TaskReplayPageInput,
  type TaskWireEvent,
} from '../../core/task-event-transport';

export type PaperPushEvent = TaskWireEvent;
export type PaperPushState = TaskPushState;
export type PaperPushChannel = string;
export type PaperPushOptions = TaskPushOptions;
export type TaskReplayPage = TaskReplayPageInput;
export type { TaskReplayIngestResult };

export const paperIngestEvent = ingestTaskEvent;
export const taskReplayIngestPage = ingestTaskReplayPage;
export const paperAttachPush = attachTaskPush;
export const paperDetachPush = detachTaskPush;
export const observePaperTask: typeof observePushFirstTask = observePushFirstTask;
export type ObservePaperTaskOptions<
  TState extends PaperPushState,
  TPage extends Record<string, unknown>,
> = PushFirstTaskObserverOptions<TState, TPage>;

export interface PaperTaskSnapshot extends TaskReplayPage {
  ok?: boolean;
  [key: string]: any;
}

interface PaperTaskObserverPorts {
  readonly channel: PaperPushChannel;
  readonly pollIntervalMs: number;
  readonly state: () => { status: string; lastEventAt: number };
  readonly taskId: () => string;
  readonly read: (taskId: string, cursor: number) => Promise<Response | null | undefined>;
  readonly consume: (event: PaperPushEvent) => unknown;
  readonly snapshot: (page: PaperTaskSnapshot) => void;
  readonly terminal: (page: PaperTaskSnapshot) => void | Promise<void>;
  readonly lost: () => void;
  readonly presentation: {
    readonly render: () => void;
    readonly progress: () => void;
    readonly activity: () => void;
  };
  readonly warn: (error: unknown) => void;
}

// Existing Paper media observation contract: five failed reads expose `lost`;
// the visible activity clock advances each second independently of transport.
const MEDIA_POLL_FAILURE_LIMIT = 5;
const MEDIA_ACTIVITY_TICK_MS = 1000;

/**
 * One push-first media task observation lifetime, shared by Podcast and Video.
 * When PushHub is connected, relies on push frames + single reconnect replay
 * without arming a periodic polling loop; falls back to bounded replay reads
 * only while the push socket is disconnected.
 */
export function createPaperTaskObserver(ports: PaperTaskObserverPorts) {
  const replay: PaperPushState = {};
  let cursor = 0;
  let failures = 0;
  let generation = 0;
  let busy: { generation: number } | null = null;
  let pollTimer: number | null = null;
  let activityTimer: number | null = null;
  let activityWanted = false;
  let visibilityCleanup: (() => void) | null = null;

  const isDocumentHidden = (): boolean => (
    typeof document !== 'undefined' && document.hidden === true
  );
  const clearActivityTimer = (): void => {
    if (activityTimer != null) window.clearInterval(activityTimer);
    activityTimer = null;
  };
  const armActivityTimer = (): void => {
    if (!activityWanted || activityTimer != null || isDocumentHidden()) return;
    activityTimer = window.setInterval(ports.presentation.activity, MEDIA_ACTIVITY_TICK_MS);
  };
  const ensureVisibilityListener = (): void => {
    if (visibilityCleanup || typeof document === 'undefined' || typeof document.addEventListener !== 'function') {
      return;
    }
    const onVisibilityChange = (): void => {
      if (!activityWanted) return;
      if (isDocumentHidden()) {
        clearActivityTimer();
      } else {
        ports.presentation.activity();
        armActivityTimer();
      }
    };
    document.addEventListener('visibilitychange', onVisibilityChange);
    visibilityCleanup = () => {
      document.removeEventListener('visibilitychange', onVisibilityChange);
    };
  };
  const stopPoll = (): void => {
    if (pollTimer != null) window.clearTimeout(pollTimer);
    pollTimer = null;
  };
  const startActivity = (): void => {
    activityWanted = true;
    ensureVisibilityListener();
    armActivityTimer();
  };
  const stop = (): void => {
    generation += 1;
    activityWanted = false;
    stopPoll();
    clearActivityTimer();
    visibilityCleanup?.();
    visibilityCleanup = null;
    paperDetachPush(replay);
  };
  const reset = (): void => {
    stop();
    cursor = failures = 0;
    replay._seqSeen = -1;
    replay._replayCursor = 0;
  };
  const paint = (changed: unknown): void => {
    if (changed) ports.presentation.render(); else ports.presentation.progress();
    ports.presentation.activity();
  };
  const attach = (): void => {
    const taskId = ports.taskId();
    const attachedGeneration = generation;
    if (!taskId) return;
    paperAttachPush(replay, taskId, {
      channel: ports.channel,
      isCurrent: () => attachedGeneration === generation && ports.taskId() === taskId,
      onReconnect: () => { void poll(); },
      onStatusChange: (connected) => {
        if (!connected) {
          if (!busy && pollTimer == null) {
            pollTimer = window.setTimeout(() => void poll(), ports.pollIntervalMs);
          }
        } else {
          stopPoll();
        }
      },
      onEvent: (event) => {
        ports.state().lastEventAt = Date.now();
        paint(paperIngestEvent(replay, event, (_state, row) => ports.consume(row)));
        if (isTaskTerminalEvent(event)) void poll();
      },
    });
  };
  const schedule = (): void => {
    stopPoll();
    attach();
    // Push-first: when PushHub is open, live frames and onReconnect drive the
    // task with zero periodic polling timer. Keep bounded replay fallback when
    // the push socket is offline or unavailable.
    if (!isTaskPushConnected()) {
      pollTimer = window.setTimeout(() => void poll(), ports.pollIntervalMs);
    }
  };
  const fail = (): void => {
    failures += 1;
    if (failures >= MEDIA_POLL_FAILURE_LIMIT) {
      stop();
      ports.lost();
    } else {
      stopPoll();
      attach();
      pollTimer = window.setTimeout(() => void poll(), ports.pollIntervalMs);
    }
  };
  const poll = async (): Promise<void> => {
    const taskId = ports.taskId();
    if (!taskId || busy?.generation === generation) return;
    stopPoll();
    const request = { generation };
    busy = request;
    const current = () => request.generation === generation && ports.taskId() === taskId;
    try {
      const transport = await ports.read(taskId, cursor);
      const response: PaperTaskSnapshot | null = transport?.ok ? await transport.json() : null;
      if (!current()) return;
      if (!response?.ok) { fail(); return; }
      failures = 0;
      const page = taskReplayIngestPage(replay, response,
        (_state, event) => ports.consume(event), cursor);
      if (page.accepted) ports.state().lastEventAt = Date.now();
      cursor = page.nextCursor;
      ports.snapshot(response);
      if (response.done) {
        stop();
        await ports.terminal(response);
        return;
      }
      if (page.changed) ports.presentation.render(); else ports.presentation.progress();
      if (ports.state().status === 'generating') startActivity();
      ports.presentation.activity();
      schedule();
    } catch (error: unknown) {
      ports.warn(error);
      if (current()) fail();
    } finally {
      if (busy === request) busy = null;
    }
  };
  return { reset, schedule, poll, startActivity, stop };
}
