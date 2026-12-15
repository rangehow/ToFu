/** bootstrap endpoint facade. Owns the read-only cold-boot aggregation path. */
import type { EndpointOptions, EndpointPorts } from './contracts';
import type { WorkspaceBootstrapPayload } from '../../core/bootstrap-hydration';

export function createBootstrapEndpoints(ports: EndpointPorts) {
  const { get } = ports;
  return {
    get: (options?: EndpointOptions) =>
      get<WorkspaceBootstrapPayload | null>(
        '/api/v4/bootstrap',
        Object.assign({ onError: 'null', coalesce: true }, options || {}),
      ),
  };
}
