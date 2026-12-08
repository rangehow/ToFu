/**
 * Responsibility: share only overlapping browser health probes and expose a
 * repeatable, lazily decoded response snapshot to independent availability
 * monitors. Entry point: createAvailabilityHealthProbeCoordinator.
 * Dependencies: one injected wire request and one timer port; owns one
 * bounded flight and never lets a hung wire promise pin every later probe.
 */

import type {
  AvailabilityHealthProbeResponse,
} from './availability-monitor-ports';

export interface AvailabilityHealthProbeSchedule {
  setTimeout(callback: () => void, delayMs: number): number;
  clearTimeout(handle: number): void;
}

export interface AvailabilityHealthProbeCoordinatorPorts {
  request(
    timeoutMs: number,
  ): Promise<AvailabilityHealthProbeResponse | null>;
  /** Deadline owner; defaults to the global browser timer. */
  schedule?: AvailabilityHealthProbeSchedule;
}

export interface AvailabilityHealthProbeCoordinator {
  /** The call that opens a flight owns its wire timeout; overlapping callers
   * join that already-bounded request and do not extend its lifecycle. A wire
   * promise that never settles is released at the same deadline so a later
   * recovery poll opens a fresh request instead of joining a dead one. */
  probe(
    timeoutMs: number,
  ): Promise<AvailabilityHealthProbeResponse | null>;
}

function repeatableResponse(
  response: AvailabilityHealthProbeResponse | null,
): AvailabilityHealthProbeResponse | null {
  if (!response) return null;
  let bodyFlight: Promise<unknown> | null = null;
  const json = typeof response.json === 'function'
    ? (): Promise<unknown> => {
      bodyFlight ??= Promise.resolve().then(() => response.json?.());
      return bodyFlight;
    }
    : undefined;
  return Object.freeze({
    ok: response.ok,
    status: response.status,
    ...(json ? { json } : {}),
  });
}

export function createAvailabilityHealthProbeCoordinator(
  ports: AvailabilityHealthProbeCoordinatorPorts,
): AvailabilityHealthProbeCoordinator {
  const schedule: AvailabilityHealthProbeSchedule = ports.schedule ?? {
    setTimeout: (callback, delayMs) => globalThis.setTimeout(callback, delayMs),
    clearTimeout: handle => globalThis.clearTimeout(handle),
  };
  let inFlight: Promise<AvailabilityHealthProbeResponse | null> | null = null;

  const probe = (
    timeoutMs: number,
  ): Promise<AvailabilityHealthProbeResponse | null> => {
    if (inFlight) return inFlight;
    const request = Promise.resolve()
      .then(() => ports.request(timeoutMs))
      .then(repeatableResponse);
    let deadline: number | null = null;
    const boundedDeadline = new Promise<AvailabilityHealthProbeResponse | null>(
      resolve => {
        deadline = schedule.setTimeout(
          () => resolve(null),
          Math.max(0, timeoutMs),
        );
      },
    );
    const flight = Promise.race([request, boundedDeadline]);
    inFlight = flight;
    const release = (): void => {
      if (deadline !== null) {
        schedule.clearTimeout(deadline);
        deadline = null;
      }
      if (inFlight === flight) inFlight = null;
    };
    void flight.then(release, release);
    // A wire promise that outlives the deadline must not surface as an
    // unhandled rejection; its result is abandoned with the flight.
    void request.catch(() => null);
    return flight;
  };

  return Object.freeze({ probe });
}
