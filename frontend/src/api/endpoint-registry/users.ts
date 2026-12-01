/** users endpoint facade. Owns wire paths and projections; transport/retry policy arrives through explicit ports. */
import type { EndpointPorts } from './contracts';

/** Owner-bound projection from the UI-language mirror contract. */
export interface UiLanguageMirror {
  ownerId: number;
  language: string | null;
  revision: number;
}

export function createUsersEndpoints(ports: EndpointPorts) {
  const { get, post, put } = ports;
  const users = {
    me: () => get('/api/v4/users/me', {
      onError: 'null', coalesce: true
    }),
    readUiLanguage: (signal?: AbortSignal) => get<UiLanguageMirror>(
      '/api/v4/users/me/ui-language', { signal }),
    initializeUiLanguage: (expectedOwnerId: number, language: string, signal?: AbortSignal) => post<UiLanguageMirror>(
      '/api/v4/users/me/ui-language', { expectedOwnerId, language }, { signal }),
    setUiLanguage: (expectedOwnerId: number, language: string, expectedRevision: number, signal?: AbortSignal) => put<UiLanguageMirror>(
      '/api/v4/users/me/ui-language', { expectedOwnerId, language, expectedRevision }, { signal }),
  };
  return users;
}
