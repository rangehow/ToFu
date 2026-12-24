/** Devices wire client: owner-scoped reads and writes of the Home's device registries.
 *
 * Paths and shapes belong to their contracts (contracts/desktop_node_v1.schema.json and
 * desktop_node_registry_v1, device_routing_v1, device_waits_v1, the browser status read and /api/health).
 * Reads settle as a `Source`: a 404/405/501 means this Home does not serve that read (an older Home, or a
 * phase that has not landed) and is reported as absent, never filled in. Writes throw the canonical ApiError.
 * Entry points: createDevicesClient. Dependencies: api/transport `request`.
 */
import { ApiError, request as transportRequest, type RequestOptions } from '../../api/transport';
import type {
  ColabSpec, DefaultKind, DefaultsView, DefaultsWriteResponse, DevicePermissions, FabricOwnerConfig, FabricSnapshot,
  HomeFacts, PermissionsView, ResourceChange, ResourceChangeDraftRequest, ResourceNetworkRouteAdvice, ResourceNetworkRouteScope, ResourceObservations, ResourceObservationScope, Source, Tiers, WireBrowserClient, WireNode, WireWait,
  ResourceWorkspaceMoveAdvice, ResourceWorkspaceMoveScope, WorkspaceMoveRecheck,
} from './model';

import type { ColabMode } from './colab-oauth';
import type { ColabAllocationResult, ColabConfigPayload, ColabConfigResult, ColabInventory } from './colab';
import type {
  GdriveConfigPayload, GdriveConfigResult, GdriveFileListResult, GdriveFileReadResult, GdriveStatus,
} from './gdrive';
import type {
  MobileLinkPayload, MobileLinkResult, RemoteAccessBinary, RemoteAccessConfigPayload, RemoteAccessStartPayload, RemoteAccessStatus,
} from './remote_access';
import {
  isValidHubSnapshot, type CloudDriveImportKnowledgeResult, type CloudDriveListResult,
  type CloudDriveReadResult, type CloudDriveWriteResult,
  type CustomResourceCreatePayload, type CustomResourcePatchPayload, type HubDiscoveryCandidate,
  type HubProbeSnapshot, type HubResourceItem, type HubSnapshot, type ProbeAllResult,
  type ResourceCharter, type ResourceCharterPatchPayload,
  type ResourceCredentialCreatePayload, type ResourceCredentialPatchPayload,
  type ResourceCredentialSummary,
} from './hub-model';

export type Request = <T = unknown>(path: string, options?: RequestOptions) => Promise<T>;

export interface PairCode {
  code: string;
  link: string;
  expires_at: number;
  ttl: number;
  command?: string;
  pending?: unknown[];
}

export interface DevicesClient {
  nodes(signal: AbortSignal): Promise<Source<WireNode[]>>;
  permissions(signal: AbortSignal): Promise<Source<PermissionsView>>;
  defaults(signal: AbortSignal): Promise<Source<DefaultsView>>;
  browsers(signal: AbortSignal): Promise<Source<WireBrowserClient[]>>;
  waits(signal: AbortSignal): Promise<Source<WireWait[]>>;
  home(signal: AbortSignal): Promise<Source<HomeFacts>>;
  fabric?(signal: AbortSignal): Promise<Source<FabricSnapshot>>;
  resourceHub?(signal: AbortSignal): Promise<Source<HubSnapshot>>;
  createHubItem?(payload: CustomResourceCreatePayload): Promise<{ item: HubResourceItem }>;
  updateHubItem?(id: string, payload: CustomResourcePatchPayload): Promise<{ item: HubResourceItem }>;
  deleteHubItem?(id: string): Promise<{ deleted: boolean; id: string }>;
  listResourceCredentials?(signal?: AbortSignal): Promise<{ credentials: ResourceCredentialSummary[] }>;
  createResourceCredential?(payload: ResourceCredentialCreatePayload): Promise<{ credential: ResourceCredentialSummary }>;
  updateResourceCredential?(id: string, payload: ResourceCredentialPatchPayload): Promise<{ credential: ResourceCredentialSummary }>;
  deleteResourceCredential?(id: string, force?: boolean): Promise<{ deleted: boolean; id: string }>;
  probeHubItem?(id: string): Promise<{ item: HubResourceItem; probe: HubProbeSnapshot }>;
  probeAllHubItems?(): Promise<ProbeAllResult>;
  discoverHubResources?(signal?: AbortSignal): Promise<{ candidates: HubDiscoveryCandidate[]; scanned_at_ms: number }>;
  listHubItemFiles?(
    id: string,
    params: { path?: string; q?: string; limit?: number },
    signal?: AbortSignal,
  ): Promise<CloudDriveListResult>;
  readHubItemFile?(
    id: string,
    payload: { path?: string; file_id?: string; max_bytes?: number },
  ): Promise<CloudDriveReadResult>;
  writeHubItemFile?(
    id: string,
    payload: { action: 'write' | 'mkdir'; path: string; content?: string },
  ): Promise<CloudDriveWriteResult>;
  importHubItemToKnowledge?(
    id: string,
    payload: { path?: string; file_id?: string; mode?: 'auto' | 'file' | 'folder'; name?: string },
  ): Promise<CloudDriveImportKnowledgeResult>;
  getResourceCharter?(path?: string, signal?: AbortSignal): Promise<{ charter: ResourceCharter; inherited_from_global: boolean }>;
  saveResourceCharter?(payload: ResourceCharterPatchPayload): Promise<{ charter: ResourceCharter; inherited_from_global: boolean }>;
  resetSupplyHealth?(supplyId?: string): Promise<{ cleared: number; remaining: number }>;
  resourceNetworkRoute?(scope: ResourceNetworkRouteScope, signal: AbortSignal): Promise<ResourceNetworkRouteAdvice>;
  resourceWorkspaceMove?(scope: ResourceWorkspaceMoveScope, signal: AbortSignal): Promise<ResourceWorkspaceMoveAdvice>;
  recheckWorkspaceMove?(scope: WorkspaceMoveRecheck, signal: AbortSignal): Promise<ResourceWorkspaceMoveAdvice>;
  resourceObservations?(scope: ResourceObservationScope, signal: AbortSignal): Promise<ResourceObservations>;
  pairCode(base: string): Promise<PairCode>;
  confirm(nodeId: string, name: string): Promise<unknown>;
  reject(nodeId: string): Promise<unknown>;
  rename(nodeId: string, name: string): Promise<unknown>;
  remove(nodeId: string): Promise<unknown>;
  setCeiling(nodeId: string, tiers: Partial<Tiers>, expectedRevision: number): Promise<DevicePermissions>;
  setDefault(kind: DefaultKind, nodeId: string | null): Promise<DefaultsWriteResponse>;
  saveFabricConfig?(config: FabricOwnerConfig, expectedVersion?: number): Promise<FabricSnapshot>;
  createResourceChange?(intent: ResourceChangeDraftRequest): Promise<ResourceChange>;
  resourceChange?(id: string, signal: AbortSignal): Promise<ResourceChange>;
  prepareResourceChange?(id: string): Promise<ResourceChange>;
  confirmResourceChange?(id: string, approval?: boolean | { workspace_exec: true }): Promise<ResourceChange>;
  colabInventory?(signal: AbortSignal): Promise<ColabInventory>;
  configureColab?(payload: ColabConfigPayload): Promise<ColabConfigResult>;
  allocateColab?(requirements?: Partial<ColabSpec>): Promise<ColabAllocationResult>;
  releaseColab?(runtimeName: string): Promise<{ released: string }>;
  cancelColabWait?(allocationId: string): Promise<{ cancelled: string }>;
  colabStatus?(signal: AbortSignal): Promise<ColabInventory>;
  authorizeColab?(
    mode: ColabMode,
    popup: boolean,
    options?: { include_drive?: boolean; drive_access_scope?: 'read_write' | 'read_only' },
  ): Promise<{ authorization_url: string; flow_id: string }>;
  disconnectColab?(): Promise<{ connected: boolean }>;
  gdriveStatus?(signal: AbortSignal): Promise<GdriveStatus>;
  configureGdrive?(payload: GdriveConfigPayload): Promise<GdriveConfigResult>;
  authorizeGdrive?(
    accessScope?: 'read_write' | 'read_only',
    includeColab?: boolean,
  ): Promise<{ authorization_url: string }>;
  disconnectGdrive?(): Promise<{ connected: boolean }>;
  gdriveFiles?(params: { folder_id?: string; q?: string; page_size?: number }, signal: AbortSignal): Promise<GdriveFileListResult>;
  gdriveReadFile?(fileId: string, maxBytes?: number): Promise<GdriveFileReadResult>;
  remoteAccessStatus?(signal: AbortSignal): Promise<RemoteAccessStatus>;
  configureRemoteAccess?(payload: RemoteAccessConfigPayload): Promise<{ config: RemoteAccessStatus['config'] }>;
  installCloudflared?(): Promise<{ binary: string; status: string; path?: string; daemon_path?: string; version?: string; detail?: string }>;
  installRemoteBinary?(binary: RemoteAccessBinary): Promise<{ binary: string; status: string; path?: string; daemon_path?: string; version?: string; detail?: string }>;
  startRemoteAccess?(payload?: RemoteAccessStartPayload): Promise<{ config: RemoteAccessStatus['config']; runtime: RemoteAccessStatus['runtime']; connect?: RemoteAccessStatus['connect'] }>;
  stopRemoteAccess?(): Promise<{ runtime: RemoteAccessStatus['runtime'] }>;
  mintMobileLink?(payload?: MobileLinkPayload): Promise<MobileLinkResult>;
  revokeApiKey?(keyId: string): Promise<unknown>;
  discoverSshHost?(nodeId: string): Promise<{ rev: number; manifest: unknown }>;
}

const NOT_SERVED = new Set([404, 405, 501]);

function failure(error: unknown): string {
  if (error instanceof Error) return error.message || error.name;
  return String(error);
}

async function read<T>(load: () => Promise<T>): Promise<Source<T>> {
  try {
    return { state: 'ok', value: await load() };
  } catch (error) {
    if (error instanceof ApiError && NOT_SERVED.has(error.status)) return { state: 'absent' };
    if (error instanceof DOMException && error.name === 'AbortError') throw error;
    return { state: 'failed', message: failure(error) };
  }
}

function list<T>(value: unknown, key: string): T[] {
  const rows = value && typeof value === 'object' ? (value as Record<string, unknown>)[key] : null;
  return Array.isArray(rows) ? rows as T[] : [];
}

const path = (id: string) => encodeURIComponent(id);

export function createDevicesClient(request: Request = transportRequest): DevicesClient {
  const get = <T>(url: string, signal: AbortSignal, query?: Record<string, unknown>) =>
    request<T>(url, { method: 'GET', signal, query, onError: 'throw' });
  const send = <T>(url: string, method: string, json?: unknown) =>
    request<T>(url, { method, json: json ?? {}, onError: 'throw' });
  return {
    nodes: signal => read(async () => list<WireNode>(await get('/api/v4/desktop/nodes', signal), 'nodes')),
    permissions: signal => read(async () => {
      const value = await get<PermissionsView>('/api/v4/devices/permissions', signal);
      if (!value || !Number.isSafeInteger(value.rev) || value.rev < 0 || !value.permissions) {
        throw new TypeError('Invalid device permissions snapshot');
      }
      return value;
    }),
    defaults: signal => read(async () => {
      const value = await get<Partial<DefaultsView>>('/api/v4/devices/defaults', signal);
      return { ...value, defaults: value?.defaults || {} };
    }),
    browsers: signal => read(async () => list<WireBrowserClient>(await get('/api/v4/browser/status', signal), 'clients')),
    waits: signal => read(async () => {
      // Every pending wait, page by page: a page is bounded by the contract, the list is not truncated.
      const waits: WireWait[] = [];
      let cursor: string | null = null;
      do {
        const page: { waits?: WireWait[]; nextCursor?: string | null } = await get(
          '/api/v4/desktop/device-waits', signal, cursor ? { cursor } : undefined);
        waits.push(...list<WireWait>(page, 'waits'));
        cursor = page?.nextCursor || null;
      } while (cursor);
      return waits;
    }),
    home: signal => read(async () => {
      const health = await get<Record<string, any>>('/api/health', signal);
      return {
        host: window.location.host,
        androidUrl: typeof health?.mobile_client_url === 'string' ? health.mobile_client_url : undefined,
        version: typeof health?.version === 'string' ? health.version : undefined,
        bootId: typeof health?.bootId === 'string' ? health.bootId : undefined,
        bootedAt: typeof health?.bootProfile?.booted_at === 'number' ? health.bootProfile.booted_at * 1000 : null,
        storage: typeof health?.storage?.backend === 'string' ? health.storage.backend : undefined,
      };
    }),
    fabric: signal => read(async () => get<FabricSnapshot>('/api/v4/devices/fabric', signal)),
    resourceHub: signal => read(async () => {
      const value = await get<unknown>('/api/v4/resources/hub', signal);
      if (!isValidHubSnapshot(value)) {
        throw new ApiError('Resource hub snapshot not served', { status: 404, code: 'resource_hub_absent' });
      }
      return value;
    }),
    createHubItem: payload => send<{ item: HubResourceItem }>('/api/v4/resources/hub/items', 'POST', payload),
    updateHubItem: (id, payload) => send<{ item: HubResourceItem }>(`/api/v4/resources/hub/items/${path(id)}`, 'PATCH', payload),
    deleteHubItem: id => request<{ deleted: boolean; id: string }>(`/api/v4/resources/hub/items/${path(id)}`, { method: 'DELETE', onError: 'throw' }),
    listResourceCredentials: signal => request<{ credentials: ResourceCredentialSummary[] }>(
      '/api/v4/resources/credentials',
      { method: 'GET', signal, onError: 'throw' },
    ),
    createResourceCredential: payload => send<{ credential: ResourceCredentialSummary }>(
      '/api/v4/resources/credentials',
      'POST',
      payload,
    ),
    updateResourceCredential: (id, payload) => send<{ credential: ResourceCredentialSummary }>(
      `/api/v4/resources/credentials/${path(id)}`,
      'PATCH',
      payload,
    ),
    deleteResourceCredential: (id, force) => request<{ deleted: boolean; id: string }>(
      `/api/v4/resources/credentials/${path(id)}`,
      { method: 'DELETE', query: force ? { force: 'true' } : undefined, onError: 'throw' },
    ),
    probeHubItem: id => send<{ item: HubResourceItem; probe: HubProbeSnapshot }>(`/api/v4/resources/hub/items/${path(id)}/probe`, 'POST', {}),
    probeAllHubItems: () => send<ProbeAllResult>('/api/v4/resources/hub/probe-all', 'POST', {}),
    discoverHubResources: signal => request<{ candidates: HubDiscoveryCandidate[]; scanned_at_ms: number }>(
      '/api/v4/resources/hub/discover',
      { method: 'GET', signal, onError: 'throw' },
    ),
    listHubItemFiles: (id, params, signal) => request<CloudDriveListResult>(
      `/api/v4/resources/hub/items/${path(id)}/files`,
      { method: 'GET', signal, query: params, onError: 'throw' },
    ),
    readHubItemFile: (id, payload) => send<CloudDriveReadResult>(
      `/api/v4/resources/hub/items/${path(id)}/files/read`,
      'POST',
      payload,
    ),
    writeHubItemFile: (id, payload) => send<CloudDriveWriteResult>(
      `/api/v4/resources/hub/items/${path(id)}/files/write`,
      'POST',
      payload,
    ),
    importHubItemToKnowledge: (id, payload) => send<CloudDriveImportKnowledgeResult>(
      `/api/v4/resources/hub/items/${path(id)}/files/import-knowledge`,
      'POST',
      payload,
    ),
    getResourceCharter: (projectPath, signal) => request<{ charter: ResourceCharter; inherited_from_global: boolean }>(
      '/api/v4/resources/charter',
      { method: 'GET', signal, query: projectPath ? { path: projectPath } : undefined, onError: 'throw' },
    ),
    saveResourceCharter: payload => send<{ charter: ResourceCharter; inherited_from_global: boolean }>(
      '/api/v4/resources/charter',
      'PUT',
      payload,
    ),
    resetSupplyHealth: supplyId => send<{ cleared: number; remaining: number }>(
      '/api/v4/resources/supply/reset-health',
      'POST',
      supplyId ? { supply_id: supplyId } : {},
    ),
    resourceObservations: (scope, signal) => get('/api/v4/resources/observations', signal, scope),
    resourceNetworkRoute: (scope, signal) => get('/api/v4/resources/network-route', signal, { ...scope }),
    resourceWorkspaceMove: (scope, signal) => get('/api/v4/resources/workspace-move', signal, { ...scope }),
    recheckWorkspaceMove: (scope, signal) => request('/api/v4/resources/workspace-move', {
      method: 'POST', json: scope, signal, onError: 'throw',
    }),
    colabInventory: signal => get('/api/v4/resources/colab', signal),
    configureColab: payload => send('/api/v4/resources/colab/config', 'PUT', payload),
    allocateColab: requirements => send(
      '/api/v4/resources/colab/allocate', 'POST',
      requirements ? { requirements } : {},
    ),
    releaseColab: runtimeName => send('/api/v4/resources/colab/release', 'POST', { runtime_name: runtimeName }),
    cancelColabWait: allocationId => send('/api/v4/resources/colab/allocations', 'POST', { allocation_id: allocationId }),
    colabStatus: signal => get('/api/v4/resources/colab/config', signal),
    authorizeColab: (mode, popup, options) => send(
      '/api/v4/resources/colab/oauth/authorize',
      'POST',
      options ? { mode, popup, ...options } : { mode, popup },
    ),
    disconnectColab: () => send('/api/v4/resources/colab', 'DELETE'),
    gdriveStatus: signal => get('/api/v4/resources/gdrive', signal),
    configureGdrive: payload => send('/api/v4/resources/gdrive/config', 'PUT', payload),
    authorizeGdrive: (accessScope, includeColab) => send(
      '/api/v4/resources/gdrive/oauth/authorize', 'POST',
      {
        ...(accessScope ? { access_scope: accessScope } : {}),
        ...(typeof includeColab === 'boolean' ? { include_colab: includeColab } : {}),
      },
    ),
    disconnectGdrive: () => send('/api/v4/resources/gdrive', 'DELETE'),
    gdriveFiles: (params, signal) => get('/api/v4/resources/gdrive/files', signal, params),
    gdriveReadFile: (fileId, maxBytes) => send(
      '/api/v4/resources/gdrive/files/read', 'POST',
      maxBytes ? { file_id: fileId, max_bytes: maxBytes } : { file_id: fileId },
    ),
    remoteAccessStatus: signal => get('/api/v4/resources/remote-access', signal),
    configureRemoteAccess: payload => send('/api/v4/resources/remote-access/config', 'PUT', payload),
    installCloudflared: () => send('/api/v4/resources/remote-access/install', 'POST', { binary: 'cloudflared' }),
    installRemoteBinary: binary => send('/api/v4/resources/remote-access/install', 'POST', { binary }),
    startRemoteAccess: payload => send('/api/v4/resources/remote-access/start', 'POST', payload ?? {}),
    stopRemoteAccess: () => send('/api/v4/resources/remote-access/stop', 'POST', {}),
    mintMobileLink: payload => send('/api/v4/resources/remote-access/mobile-link', 'POST', payload ?? {}),
    revokeApiKey: keyId => request(`/api/v4/keys/${path(keyId)}`, { method: 'DELETE', onError: 'throw' }),
    createResourceChange: intent => send('/api/v4/resources/changes', 'POST', intent),
    resourceChange: (id, signal) => get(`/api/v4/resources/changes/${path(id)}`, signal),
    prepareResourceChange: id => send(`/api/v4/resources/changes/${path(id)}/prepare`, 'POST'),
    confirmResourceChange: (id, approval) => send(
      `/api/v4/resources/changes/${path(id)}/confirm`, 'POST',
      approval === true ? { follow_delegated_providers: true } : approval || undefined,
    ),
    // The mint route ignores a body kind: the redeeming node declares its own kind.
    pairCode: base => request<PairCode>('/api/v4/desktop/pair-code', {
      method: 'POST', query: base ? { base } : {}, onError: 'throw',
    }),
    confirm: (nodeId, name) => send(`/api/v4/desktop/nodes/${path(nodeId)}/confirm`, 'POST', name ? { name } : {}),
    reject: nodeId => send(`/api/v4/desktop/nodes/${path(nodeId)}/reject`, 'POST'),
    rename: (nodeId, name) => send(`/api/v4/desktop/nodes/${path(nodeId)}`, 'PATCH', { name }),
    remove: nodeId => request(`/api/v4/desktop/nodes/${path(nodeId)}`, { method: 'DELETE', onError: 'throw' }),
    setCeiling: (nodeId, tiers, expectedRevision) => send<DevicePermissions>(
      `/api/v4/devices/${path(nodeId)}/ceiling`, 'PUT', { tiers, expected_revision: expectedRevision }),
    setDefault: (kind, nodeId) => send<DefaultsWriteResponse>('/api/v4/devices/defaults', 'PUT', { [kind]: nodeId }),
    saveFabricConfig: (config, expectedVersion) => send<FabricSnapshot>(
      '/api/v4/devices/fabric/config', 'PUT',
      expectedVersion === undefined ? config : { ...config, expected_version: expectedVersion },
    ),
    discoverSshHost: nodeId => send<{ rev: number; manifest: unknown }>(
      `/api/v4/devices/fabric/ssh-hosts/${path(nodeId)}/discover`, 'POST',
    ),
  };
}
