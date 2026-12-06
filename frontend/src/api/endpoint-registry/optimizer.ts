/** optimizer endpoint facade. Owns wire paths and projections; transport/retry policy arrives through explicit ports. */
import type { EndpointPorts, EndpointOptions } from './contracts';
interface OptimizerEvidence {
  source_coverage: {scheduler: 'lifetime'; latest_cost_date: string | null; prior_actions: 'latest_receipts'};
  failing_scheduled_tasks: object[];
  idle_proactive_tasks: object[];
  prior_actions: object[];
}

export function createOptimizerEndpoints(ports: EndpointPorts) {
  const { get, post } = ports;
  const optimizer = {
    evidence: () => get<OptimizerEvidence>('/api/v4/optimizer/evidence'),
    proposals: (limit: number)        => get('/api/v4/optimizer/proposals', { query: { limit: limit || 60 } }),
    approve:   (id: string)           => post(`/api/v4/optimizer/proposals/${encodeURIComponent(id)}/approve`, undefined),
    reject:    (id: string, reason: string)   => post(`/api/v4/optimizer/proposals/${encodeURIComponent(id)}/reject`, { reason: reason || '' }),
    revert:    (id: string)           => post(`/api/v4/optimizer/proposals/${encodeURIComponent(id)}/revert`, undefined),
    runNow:    (opts?: EndpointOptions)         => post('/api/v4/optimizer/run-now', Object.assign({ dry_run: false, window_hours: 24 }, opts || {})),
  };
  return optimizer;
}
