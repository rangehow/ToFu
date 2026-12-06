/** optimizer endpoint facade. Owns wire paths and projections; transport/retry policy arrives through explicit ports. */
import type { EndpointPorts } from './contracts';
interface OptimizerEvidence {
  source_coverage: {scheduler: 'lifetime'; latest_cost_date: string | null; prior_actions: 'latest_receipts'};
  failing_scheduled_tasks: object[];
  idle_proactive_tasks: object[];
  prior_actions: object[];
}

interface OptimizerRunInput {
  dry_run?: boolean;
  window_hours?: number;
}
interface OptimizerRun {
  run_id: string;
  summary: { proposals: object[]; pending_review: object[]; applied: object[]; reverts: object[] };
}

export function createOptimizerEndpoints(ports: EndpointPorts) {
  const { get, post } = ports;
  const optimizer = {
    evidence: () => get<OptimizerEvidence>('/api/v4/optimizer/evidence'),
    proposals: (limit: number)        => get('/api/v4/optimizer/proposals', { query: { limit: limit || 60 } }),
    approve:   (id: string)           => post(`/api/v4/optimizer/proposals/${encodeURIComponent(id)}/approve`, undefined, { onError: "throw" }),
    reject:    (id: string, reason: string)   => post(`/api/v4/optimizer/proposals/${encodeURIComponent(id)}/reject`, { reason: reason || '' }),
    revert:    (id: string)           => post(`/api/v4/optimizer/proposals/${encodeURIComponent(id)}/revert`, undefined, { onError: "throw" }),
    newRunKey: ports.newIdempotencyKey,
    runNow: (input?: OptimizerRunInput, key = ports.newIdempotencyKey()) =>
      post<OptimizerRun>('/api/v4/optimizer/run-now', input ?? {}, {
        headers: { 'Idempotency-Key': key },
        onError: 'throw',
      }),
  };
  return optimizer;
}
