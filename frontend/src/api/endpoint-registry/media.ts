/** media endpoint facade. Owns wire paths and projections; transport/retry policy arrives through explicit ports. */
import type {
  CreateMediaGenerationRequest,
  ListMediaGenerationsResponse,
  MediaCapabilitiesCatalog,
  MediaGenerationJob,
  MediaGenerationStatus,
  MediaModality,
} from '../media-generation.generated';
import type { EndpointPorts } from './contracts';

export interface ListMediaGenerationsQuery {
  modality?: MediaModality;
  status?: MediaGenerationStatus;
  conversation_id?: string;
  limit?: number;
}

export function createMediaEndpoints(ports: EndpointPorts) {
  const { request, get, post, del } = ports;
  const media = {
    upload: (formData: FormData, options: { signal?: AbortSignal } = {}) => request('/api/v4/media/attachments', {
      method: 'POST', body: formData, timeout: 0, signal: options.signal,
    }),
    // .zip/.tar(.gz) drop on the composer → stored verbatim (never extracted)
    // in a fresh managed workspace directory. Needs no pre-attached project.
    storeArchive: (formData: FormData, options: { signal?: AbortSignal } = {}) => request('/api/v4/media/attachments/archive', {
      method: 'POST', body: formData, timeout: 0, signal: options.signal,
    }),
    get: (attachmentId: string) => get(
      `/api/v4/media/attachments/${encodeURIComponent(attachmentId)}`,
      { onError: 'null' },
    ),
    remove: (attachmentId: string) => del(
      `/api/v4/media/attachments/${encodeURIComponent(attachmentId)}`,
      { query: { draft: 1 }, onError: 'null' },
    ),

    /** Unified multimodal generation (`tofu.media-generation/v1`). */
    capabilities: (options: { signal?: AbortSignal } = {}) => get<MediaCapabilitiesCatalog | null>(
      '/api/v4/media/capabilities',
      { onError: 'null', signal: options.signal },
    ),
    listGenerations: (query: ListMediaGenerationsQuery = {}, options: { signal?: AbortSignal } = {}) => {
      const params: Record<string, string | number> = {};
      if (query.modality) params.modality = query.modality;
      if (query.status) params.status = query.status;
      if (query.conversation_id) params.conversation_id = query.conversation_id;
      if (typeof query.limit === 'number' && query.limit > 0) params.limit = query.limit;
      return get<ListMediaGenerationsResponse | null>(
        '/api/v4/media/generations',
        { query: params, onError: 'null', signal: options.signal },
      );
    },
    createGeneration: (
      body: CreateMediaGenerationRequest,
      options: { signal?: AbortSignal; timeout?: number } = {},
    ) => post<MediaGenerationJob>(
      '/api/v4/media/generations',
      body,
      { signal: options.signal, timeout: options.timeout ?? 240_000 },
    ),
    getGeneration: (generationId: string, options: { signal?: AbortSignal } = {}) => get<MediaGenerationJob | null>(
      `/api/v4/media/generations/${encodeURIComponent(generationId)}`,
      { onError: 'null', signal: options.signal },
    ),
    cancelGeneration: (generationId: string) => post<MediaGenerationJob | null>(
      `/api/v4/media/generations/${encodeURIComponent(generationId)}/cancel`,
      {},
      { onError: 'null' },
    ),
    assetUrl: (assetId: string, options: { download?: boolean } = {}): string => {
      const base = `/api/v4/media/assets/${encodeURIComponent(assetId)}`;
      return options.download ? `${base}?download=1` : base;
    },
  };
  return media;
}
