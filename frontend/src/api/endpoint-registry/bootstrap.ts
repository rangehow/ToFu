/** bootstrap endpoint facade. Owns the read-only cold-boot aggregation path. */
import type { EndpointOptions, EndpointPorts } from './contracts';
import type { BootstrapSectionKey, WorkspaceBootstrapPayload } from '../../core/bootstrap-hydration';

export interface BootstrapRequestOptions extends EndpointOptions {
  exclude?: readonly BootstrapSectionKey[];
}

export function createBootstrapEndpoints(ports: EndpointPorts) {
  const { get } = ports;
  return {
    get: (options?: BootstrapRequestOptions) => {
      const { exclude, ...rest } = options || {};
      const excluded = Array.isArray(exclude)
        ? exclude.map((section) => String(section).trim()).filter(Boolean)
        : [];
      const requestOptions: EndpointOptions = Object.assign({ onError: 'null', coalesce: true }, rest);
      if (excluded.length > 0) {
        requestOptions.query = Object.assign({}, rest.query, { exclude: excluded.join(',') });
      }
      return get<WorkspaceBootstrapPayload | null>('/api/v4/bootstrap', requestOptions);
    },
  };
}
