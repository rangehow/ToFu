/** Devices fleet projection: pure functions from the Home's read models to the rows the page draws.
 *
 * Every machine that is not the Home is an equal node (docs/MULTI_DEVICE_NETWORK_DESIGN.md §5). The page
 * reads several owner-scoped registries and this module joins them, keyed by node ID:
 * - nodes: GET /api/v4/desktop/nodes (contracts/desktop_node_v1.schema.json `Node`, registry fields from
 *   contracts/desktop_node_registry_v1.schema.json);
 * - permissions + liveness window: GET /api/v4/devices/permissions (contracts/device_routing_v1.schema.json);
 * - defaults per kind: GET /api/v4/devices/defaults (same contract);
 * - browsers: GET /api/v4/browser/status `clients` (connected extensions only);
 * - waits: GET /api/v4/desktop/device-waits (contracts/device_waits_v1.schema.json);
 * - Home facts: GET /api/health.
 * A source the Home does not serve or that failed is carried as such; nothing is guessed in its place.
 * Entry points: projectFleet, tierChipState, capabilityAvailability, summarizeFleet. Dependencies: none.
 */

import type { HubSnapshot } from './hub-model';

export const TIERS = ['read', 'write', 'exec', 'gui', 'egress', 'codex_login'] as const;
export type Tier = typeof TIERS[number];
export type Tiers = Record<Tier, boolean>;

export type DeviceKind = 'self' | 'computer' | 'server' | 'browser';
export const KIND_ORDER: readonly DeviceKind[] = ['self', 'computer', 'server', 'browser'];
/** Kinds the Home can mark a default for (owner decision 7). */
export const DEFAULT_KINDS = ['computer', 'server', 'browser'] as const;
export type DefaultKind = typeof DEFAULT_KINDS[number];

export interface WireSystem {
  os?: string; release?: string; version?: string; arch?: string;
  shells?: { available?: string[]; default?: string };
}

export interface WireNode {
  node_id: string | null;
  name: string;
  online: boolean;
  last_seen?: number | null;
  platform?: string;
  version?: string;
  outdated?: boolean;
  system?: WireSystem | null;
  share_roots?: Array<string | { name?: string; path?: string }>;
  tiers: Partial<Tiers>;
  credential: { id: string; name: string | null; created_at?: unknown } | null;
  attachment?: 'paired' | 'process';
  state?: 'pending' | 'active' | 'revoked' | 'conflict';
  kind?: 'computer' | 'server';
  fingerprint?: string;
  paired_at?: number | null;
  confirmed_at?: number | null;
  route?: string;
  rtt_ms?: number | null;
  running?: number;
}

export interface DevicePermissions {
  node_id: string;
  home: Tiers;
  device: Tiers | null;
  effective: Tiers;
  /** Revision of the owner's shared device-policy record (zero before its first write). */
  rev: number;
}

export interface PermissionsView {
  permissions: Record<string, DevicePermissions>;
  rev: number;
  liveness_window_s?: number;
}

export interface DefaultsView {
  defaults: Partial<Record<DefaultKind, string | null>>;
  rev?: number;
}

export interface DefaultsWriteResponse {
  defaults: Record<DefaultKind, string | null>;
  rev: number;
  execution: 'applied' | 'refused' | 'unavailable' | 'not_split';
}

export interface WireBrowserClient {
  client_id: string;
  name?: string;
  profile?: string;
  ext_version?: string;
  chrome_major?: number;
  last_poll?: number;
  seconds_ago?: number;
  capabilities?: string[];
}

export interface WireWait {
  waitId?: string;
  conversationId?: string;
  device?: { selector?: string; agentId?: string | null; name?: string | null };
}

export interface HomeFacts {
  androidUrl?: string;
  version?: string;
  bootId?: string;
  bootedAt?: number | null;
  storage?: string;
  host: string;
}

export interface FabricAccelerator {
  kind: string;
  model?: string;
  count: number;
  memory_gib_per_device?: number;
}

export interface FabricComputeFacts {
  cpu_cores?: number;
  memory_gib?: number;
  accelerators?: FabricAccelerator[];
}

export type FabricReachabilityState =
  | 'unknown' | 'reachable' | 'auth_required' | 'unavailable' | 'policy_denied' | 'degraded' | 'stale';

export type ResourceObservationScope =
  | { node: string; workspace?: never }
  | { workspace: string; node?: never };

export interface ResourceObservation {
  node_id: string;
  name: string;
  online: boolean;
  report?: {
    source: 'local' | 'native' | 'ssh' | 'service';
    observed_at: number;
    stale: boolean;
  };
  compute?: FabricComputeFacts;
  storage?: {
    scope: 'node_report' | 'home_data_volume';
    disk_total_gib?: number;
    disk_free_gib?: number;
  };
  runtimes?: Record<string, { available: boolean; version?: string }>;
  network?: { states: Partial<Record<FabricReachabilityState, number>> };
}

export interface ResourceObservations {
  evidence: 'resource_observations';
  workspace?: string;
  nodes: ResourceObservation[];
}

export interface FabricReachabilityCell {
  target: string;
  state: FabricReachabilityState;
  evidence_source: 'probe' | 'real_request';
  observed_at: number;
  latency_ms?: number;
  http_status?: number;
  detail?: string;
}

export interface FabricSharedResource {
  export_id: string;
  provider_node_id: string;
  target: string;
  bridge_kind: 'service_relay' | 'task_scoped_egress' | 'network_gateway';
  authorized: boolean;
}

export interface ResourceNetworkRouteScope {
  network: string;
  workspace?: string;
}

export interface ResourceNetworkRouteAdvice {
  evidence: 'authorized_resource_placement';
  network: {
    consumer: string;
    target: string;
    mode?: 'service_relay';
    state?: 'approval_required';
    provider?: string;
    protocol?: string;
  };
}

export interface ResourceWorkspaceMoveScope {
  workspace: string;
  destination_node?: string;
  workspace_exec?: true;
}

interface WorkspaceMoveRoot {
  node: string;
  name: string;
  path: string;
}

interface WorkspaceMoveCheck {
  message?: string;
  error?: { message: string };
}

export interface ResourceWorkspaceMoveAdvice {
  evidence: 'proposed_workspace_move';
  workspace_move: {
    address: string;
    workspace_name: string;
    source: WorkspaceMoveRoot;
    destination: WorkspaceMoveRoot;
    execution: WorkspaceMoveCheck & { state: 'authorized' | 'approval_required' | 'unavailable' };
    runtimes?: WorkspaceMoveCheck & { state: 'available' | 'unavailable'; required: string[] };
    network?: WorkspaceMoveCheck & {
      state: 'authorized' | 'approval_required' | 'unavailable' | 'unchecked';
      service_reviews?: unknown[];
    };
    review_request?: unknown;
  };
}

export type FabricNetworkResourceAccess = 'home_web_read' | 'paired_web_read' | 'home_command_tcp' | 'paired_tcp';

export interface FabricNetworkResourceProvider {
  node_id: string;
  protocol: 'http' | 'https' | 'tcp';
  online: boolean;
  reachability: FabricReachabilityState;
  access: FabricNetworkResourceAccess[];
}

export interface FabricNetworkResource {
  id: string;
  address: string;
  name: string;
  kind: 'public_page' | 'public_site' | 'service';
  access: FabricNetworkResourceAccess[];
  follows_delegation: boolean;
  providers?: FabricNetworkResourceProvider[];
}

export interface FabricResourceSummary {
  id: string;
  kind: 'workspace' | 'model_service' | 'compute' | 'service' | 'browser' | 'terminal';
  name: string;
  health: 'healthy' | 'degraded' | 'offline' | 'unknown';
  capabilities: string[];
  root?: string;
  filesystem_id?: string;
}

export interface FabricNodeSummary {
  id: string;
  name: string;
  online: boolean;
  roles: string[];
  labels: string[];
  access: Array<'local' | 'native' | 'ssh' | 'service'>;
  resources: FabricResourceSummary[];
  compute?: FabricComputeFacts;
  storage?: { disk_total_gib: number; disk_free_gib: number };
  runtimes?: string[];
  reachability?: FabricReachabilityCell[];
  shared_resources?: FabricSharedResource[];
  discovery_state?: 'complete' | 'partial' | 'basic' | 'unavailable';
}

export interface FabricWorkspaceSummary {
  id: string;
  name: string;
  requirements?: { runtimes?: string[]; services?: Record<string, string> };
  bindings: Array<{
    alias: string; node_id: string; resource_id: string; mode: 'read_only' | 'read_write';
    uri?: string; primary?: boolean;
  }>;
}

export interface FabricServiceSummary {
  id: string;
  node_id: string;
  environment: 'development' | 'test' | 'production';
  health: 'healthy' | 'degraded' | 'offline' | 'unknown';
  revision?: string;
  dependencies: string[];
}

export interface FabricReachabilityMatrix {
  generated_at: number;
  targets: string[];
  rows: Array<{ node_id: string; online: boolean; cells: FabricReachabilityCell[] }>;
}

export interface FabricResourceCenter {
  counts: {
    nodes: number;
    nodes_online: number;
    resources: number;
    model_services: number;
    workspaces: number;
    services: number;
    network_exports?: number;
    graph_entities?: number;
    graph_edges?: number;
  };
  nodes: FabricNodeSummary[];
  workspaces: FabricWorkspaceSummary[];
  services: FabricServiceSummary[];
  reachability_matrix?: FabricReachabilityMatrix;
  network_exports?: FabricSharedResource[];
  delegated_public_web?: { target: string; paired_nodes: boolean; from_site?: boolean }[];
  network_resources?: FabricNetworkResource[];
  discovered?: {
    workspaces?: { node_id: string; directory_id: string; name: string }[];
    services?: {
      id: string; address: string;
      reviewable?: boolean;
      providers: (NamedServiceOfferSelector & { reviewable?: boolean })[];
    }[];
  };
}

export interface FabricGraph {
  schema: string;
  home_id: string;
  generated_at: number;
  entities: Array<{ id: string; kind: string; label: string; node_id?: string; health?: string; tags?: string[] }>;
  edges: Array<{ from: string; to: string; kind: string; authorized: boolean; state?: string; caveat?: string }>;
}

export interface FabricOwnerConfig {
  home_roots: Record<string, unknown>[];
  ssh_hosts: Record<string, unknown>[];
  service_nodes: Record<string, unknown>[];
  grants: Record<string, unknown>[];
  workspaces: Record<string, unknown>[];
  services: Record<string, unknown>[];
  network_exports: Record<string, unknown>[];
  task_network_grants: Record<string, unknown>[];
  ssh_manifests: Record<string, unknown>[];
}

export interface FabricSnapshot {
  available: boolean;
  can_manage?: boolean;
  change_drafts?: boolean;
  rev: number;
  config: FabricOwnerConfig;
  resource_center: FabricResourceCenter | null;
  graph: FabricGraph | null;
}

/** One read: served, not served by this Home (an older Home or a phase not landed), or failed. */
export type Source<T> =
  | { state: 'ok'; value: T }
  | { state: 'absent' }
  | { state: 'failed'; message: string };

export interface FleetSources {
  nodes: Source<WireNode[]>;
  permissions: Source<PermissionsView>;
  defaults: Source<DefaultsView>;
  browsers: Source<WireBrowserClient[]>;
  waits: Source<WireWait[]>;
  home: Source<HomeFacts>;
  fabric?: Source<FabricSnapshot>;
  hub?: Source<HubSnapshot>;
}

export type DeviceState = 'online' | 'offline' | 'never' | 'pending' | 'conflict';

/** How a capability chip reads: effective on, allowed here but off on the device, or off on this Home. */
export type ChipState = 'on' | 'device-off' | 'home-off' | 'unknown-home';

/** Why a capability is unavailable: this Tofu's limit, the device's own switch, or no support at all. */
export type CapabilityReason = 'home' | 'device' | 'unsupported';
export interface CapabilityAvailability {
  on: Tier[];
  off: Array<{ tier: Tier; reason: CapabilityReason }>;
}

/** One device's usable and unusable capabilities, with the side that blocked each one. */
export function capabilityAvailability(row: DeviceRow): CapabilityAvailability {
  const on: Tier[] = [];
  const off: CapabilityAvailability['off'] = [];
  for (const tier of TIERS) {
    const state = tierChipState(row, tier);
    if (state === 'on' || state === 'unknown-home') {
      on.push(tier);
      continue;
    }
    // Reading shared folders is the paired-device floor; only an offline device loses it.
    if (tier === 'read' && state !== null && row.state === 'online') {
      on.push(tier);
      continue;
    }
    if (state === 'home-off') off.push({ tier, reason: 'home' });
    else if (state === 'device-off') off.push({ tier, reason: row.declared[tier] === undefined ? 'unsupported' : 'device' });
    else off.push({ tier, reason: 'unsupported' });
  }
  return { on, off };
}

/** Names minted by the installer carry no owner meaning; the page shows the device's role instead. */
export function isGeneratedName(name: string): boolean {
  return /^(?:browser-ext-preseed|tofu-desktop|tofu-node|desktop-node)[-_]/i.test(name);
}

export interface DeviceRow {
  key: string;
  nodeId: string | null;
  credentialId: string | null;
  kind: DeviceKind;
  name: string;
  state: DeviceState;
  lastSeenMs: number | null;
  rttMs: number | null;
  version: string;
  outdated: boolean;
  system: string;
  route: string;
  fingerprint: string;
  shareRoots: string[];
  running: number;
  waiting: number;
  declared: Partial<Tiers>;
  permissions: DevicePermissions | null;
  isDefault: boolean;
  capabilities: string[];
  inProcess: boolean;
}

export interface Fleet {
  rows: DeviceRow[];
  groups: Array<{ kind: DeviceKind; rows: DeviceRow[] }>;
  livenessWindowS: number | null;
  defaults: Partial<Record<DefaultKind, string | null>> | null;
}

function text(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

export function describeSystem(system: WireSystem | null | undefined, platform = ''): string {
  if (!system) return platform;
  const os = [text(system.os), text(system.release)].filter(Boolean).join(' ');
  return [os || platform, text(system.arch)].filter(Boolean).join(' · ');
}

function shareRootLabel(root: string | { name?: string; path?: string }): string {
  if (typeof root === 'string') return root;
  return text(root.path) || text(root.name);
}

function nodeKind(node: WireNode): DeviceKind {
  // A node that predates the declared kind ran the desktop node program, which is a computer.
  return node.kind === 'server' ? 'server' : 'computer';
}

function nodeState(node: WireNode): DeviceState {
  if (node.state === 'pending') return 'pending';
  if (node.state === 'conflict') return 'conflict';
  if (node.online) return 'online';
  return node.last_seen ? 'offline' : 'never';
}

/** Project every source into grouped rows. Revoked nodes are gone from the fleet. */
export function projectFleet(sources: FleetSources): Fleet {
  const permissions = sources.permissions.state === 'ok' ? sources.permissions.value : null;
  const defaults = sources.defaults.state === 'ok' ? sources.defaults.value.defaults : null;
  const waitsByNode = new Map<string, number>();
  if (sources.waits.state === 'ok') {
    for (const wait of sources.waits.value) {
      const id = wait.device?.agentId;
      if (id) waitsByNode.set(id, (waitsByNode.get(id) || 0) + 1);
    }
  }
  const rows: DeviceRow[] = [];
  if (sources.home.state === 'ok') {
    rows.push({
      key: 'self', nodeId: null, credentialId: null, kind: 'self', name: sources.home.value.host,
      state: 'online', lastSeenMs: null, rttMs: null, version: text(sources.home.value.version),
      outdated: false, system: '', route: 'local', fingerprint: '', shareRoots: [], running: 0, waiting: 0,
      declared: {}, permissions: null, isDefault: false, capabilities: [], inProcess: true,
    });
  }
  if (sources.nodes.state === 'ok') {
    for (const node of sources.nodes.value) {
      if (node.state === 'revoked') continue;
      const kind = nodeKind(node);
      const nodeId = node.node_id || null;
      const permission = nodeId && permissions ? permissions.permissions[nodeId] || null : null;
      rows.push({
        key: nodeId ? `node:${nodeId}` : `credential:${node.credential?.id || node.name}`,
        nodeId,
        credentialId: node.credential?.id || null,
        kind,
        name: node.name || nodeId || '',
        state: nodeState(node),
        lastSeenMs: typeof node.last_seen === 'number' ? node.last_seen * 1000 : null,
        rttMs: typeof node.rtt_ms === 'number' ? node.rtt_ms : null,
        version: text(node.version),
        outdated: node.outdated === true,
        system: describeSystem(node.system, text(node.platform)),
        route: node.attachment === 'process' ? 'local' : text(node.route),
        fingerprint: text(node.fingerprint),
        shareRoots: (node.share_roots || []).map(shareRootLabel).filter(Boolean),
        running: typeof node.running === 'number' ? node.running : 0,
        waiting: nodeId ? waitsByNode.get(nodeId) || 0 : 0,
        declared: node.tiers || {},
        permissions: permission,
        isDefault: !!(nodeId && defaults && kind !== 'self' && defaults[kind as DefaultKind] === nodeId),
        capabilities: [],
        inProcess: node.attachment === 'process',
      });
    }
  }
  if (sources.browsers.state === 'ok') {
    for (const client of sources.browsers.value) {
      const label = [text(client.name), text(client.profile)].filter(Boolean).join(' · ');
      rows.push({
        key: `browser:${client.client_id}`, nodeId: client.client_id, credentialId: null, kind: 'browser',
        name: label || `Chromium ${client.chrome_major || ''}`.trim(),
        state: 'online',
        lastSeenMs: typeof client.last_poll === 'number' ? client.last_poll * 1000 : null,
        rttMs: null, version: text(client.ext_version), outdated: false,
        system: client.chrome_major ? `Chromium ${client.chrome_major}` : '', route: 'extension',
        fingerprint: '', shareRoots: [], running: 0, waiting: 0, declared: {}, permissions: null,
        isDefault: !!(defaults && defaults.browser === client.client_id),
        capabilities: Array.isArray(client.capabilities) ? client.capabilities : [], inProcess: false,
      });
    }
  }
  const groups = KIND_ORDER
    .map(kind => ({ kind, rows: rows.filter(row => row.kind === kind) }))
    .filter(group => group.rows.length > 0);
  return {
    rows,
    groups,
    livenessWindowS: permissions && typeof permissions.liveness_window_s === 'number'
      ? permissions.liveness_window_s : null,
    defaults,
  };
}

/** Chip for one tier. Without the Home ceiling read the device's own declaration is all that is known. */
export function tierChipState(row: DeviceRow, tier: Tier): ChipState | null {
  if (row.permissions) {
    const home = tier === 'read' || row.permissions.home[tier];
    const device = row.permissions.device ? row.permissions.device[tier] : row.declared[tier] === true;
    if (!home) return 'home-off';
    return device ? 'on' : 'device-off';
  }
  if (row.declared[tier] === undefined) return null;
  return row.declared[tier] ? 'unknown-home' : 'device-off';
}

export interface FleetSummary {
  online: number;
  total: number;
  attention: number;
}

/** Counts for the sidebar pill. The Home itself is not counted; pending and conflicting nodes need attention. */
export function summarizeFleet(fleet: Fleet): FleetSummary {
  const nodes = fleet.rows.filter(row => row.kind !== 'self');
  return {
    online: nodes.filter(row => row.state === 'online').length,
    total: nodes.length,
    attention: nodes.filter(row => row.state === 'pending' || row.state === 'conflict').length,
  };
}

/** Coarse relative age for "last seen" labels; the exact time is the label's title. */
export function ageParts(thenMs: number, nowMs: number): { unit: 's' | 'm' | 'h' | 'd'; value: number } {
  const seconds = Math.max(0, Math.round((nowMs - thenMs) / 1000));
  if (seconds < 60) return { unit: 's', value: seconds };
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return { unit: 'm', value: minutes };
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return { unit: 'h', value: hours };
  return { unit: 'd', value: Math.floor(hours / 24) };
}

/** Presets offered when confirming a node: the Home ceiling only; the device keeps its own switch. */
export const PRESETS = {
  read: { read: true, write: false, exec: false, gui: false, egress: false, codex_login: false },
  developer: { read: true, write: true, exec: true, gui: false, egress: false, codex_login: false },
  full: { read: true, write: true, exec: true, gui: true, egress: true, codex_login: true },
} as const satisfies Record<string, Tiers>;
export type PresetName = keyof typeof PRESETS;

export interface ColabSpec {
  variant: string;
  accelerator: string;
  shape: string;
}

type SingleResourceChangeIntent =
  | { operation: 'register_ssh'; host: string; user: string; host_key_sha256: string;
      port?: number; name?: string; known_hosts?: string; workspace_root?: string; workspace_write?: boolean }
  | { operation: 'register_service'; name: string; endpoint: string }
  | { operation: 'share_public_page'; endpoint: string; paired_nodes?: boolean; follow_delegated_providers?: boolean }
  | { operation: 'share_public_page_from_site'; endpoint: string; follow_delegated_providers?: boolean }
  | { operation: 'revoke_public_page'; endpoint: string }
  | { operation: 'share_public_site'; endpoint: string; paired_nodes?: boolean; follow_delegated_providers?: boolean }
  | { operation: 'revoke_public_site'; endpoint: string }
  | { operation: 'set_public_web_audience'; endpoint: string; scope: 'page' | 'site'; paired_nodes: boolean }
  | { operation: 'share_http_service'; service_id: string; endpoint: string; paired_nodes?: boolean }
  | { operation: 'revoke_http_service'; service_id: string }
  | { operation: 'share_tcp_service'; service_id: string; endpoint: string; audience?: 'paired_nodes' | 'home_commands' | 'home_and_paired_nodes' }
  | { operation: 'revoke_tcp_service'; service_id: string }
  | { operation: 'extend_named_service_access'; service_id: string; consumer: string; endpoint: string; providers: string[] }
  | { operation: 'prepare_colab'; requirements?: Partial<ColabSpec> }
  | { operation: 'register_workspace'; name: string; workspace_root: string; workspace_write?: boolean;
      workspace_exec?: boolean;
      native?: { node_id: string; root_id: string; filesystem_id: string } }
  | { operation: 'set_workspace_requirements'; workspace: string;
      workspace_requirements: { runtimes?: string[]; services?: Record<string, string> } }
  | { operation: 'enable_workspace_execution'; workspace: string; alias?: string }
  | { operation: 'move_workspace'; workspace_id: string; target_resource_id: string; alias?: string }
  | { operation: 'rollback_workspace'; change_id: string }
  | { operation: 'move_service'; service_id: string; endpoint: string; health_endpoint?: string }
  | { operation: 'move_named_service'; service_id: string; sources: [string, string][];
      destination: string; destination_node: string; endpoint: string }
  | { operation: 'rollback_service'; change_id: string; health_endpoint?: string }
  | { operation: 'move_model_endpoint'; deployment_id: string; target_connection_id: string; catalog_endpoint?: string }
  | { operation: 'rollback_model_endpoint'; change_id: string }
  | { operation: 'deploy_oci_service'; spec: { name: string; image: string; container_port: number; readiness_path?: string } };

export interface NamedServiceOfferSelector {
  node_id: string;
  protocol: FabricNetworkResourceProvider['protocol'];
}

export type DiscoveredResourceReview =
  | { operation: 'register_workspace'; paired_workspace: { node: string; directory_id: string } }
  | { operation: 'share_named_service'; service_id: string; paired_nodes?: boolean; offer?: NamedServiceOfferSelector; offer_digest?: string }
  | { operation: 'extend_named_service_access'; service_id: string; consumer: string; grant: string };

export type ServiceAccessReviewRequest = Extract<DiscoveredResourceReview, { grant: string }>;

export type CommandAccessPrerequisiteRequest = Extract<SingleResourceChangeIntent | DiscoveredResourceReview,
  { operation: 'enable_workspace_execution' | 'share_public_page' | 'share_public_page_from_site' | 'share_named_service' }>
  | ServiceAccessReviewRequest
  | { operation: 'set_public_web_audience'; endpoint: string; scope: 'page' | 'site'; paired_nodes: true };

export interface WorkspaceMoveReviewRequest {
  operation: 'move_workspace';
  selection: {
    workspace: string;
    destination_node: string;
    destination_directory: string;
    placement_digest: string;
    workspace_exec?: true;
  };
}

export interface WorkspaceMoveRecheck {
  workspace_move: WorkspaceMoveReviewRequest['selection'];
  runtimes?: string[];
  services?: Record<string, string>;
}

export type CommandAccessReviewRequest = {
  operation: 'approve_command_access';
  changes: CommandAccessPrerequisiteRequest[];
};

interface WorkspaceExecutionReview {
  node_id: string;
  path: string;
  addresses: string[];
}

interface CommandAccessPreviewItem {
  preview: {
    address?: string;
    node_name?: string;
    site?: string;
    intent: Extract<SingleResourceChangeIntent, {
      operation: 'enable_workspace_execution' | 'share_public_page' | 'share_http_service'
        | 'share_public_page_from_site' | 'share_tcp_service' | 'extend_named_service_access' | 'set_public_web_audience';
    }>;
  };
  workspace_execution_review?: WorkspaceExecutionReview;
}

export type ResourceChangeIntent = SingleResourceChangeIntent | {
  operation: 'approve_command_access';
  changes: CommandAccessPreviewItem[];
  follow_delegated_providers: boolean;
};

export type ResourceChangeRequest = SingleResourceChangeIntent | DiscoveredResourceReview
  | CommandAccessReviewRequest | WorkspaceMoveReviewRequest;

export interface ResourceReviewOrigin {
  conversation_id: string;
  turn_id: string;
  round: number;
}

export type ResourceChangeDraftRequest = ResourceChangeRequest & {
  review_origin?: ResourceReviewOrigin;
  replace_review?: string;
};

export interface ResourceChange {
  id: string;
  state: 'awaiting_confirmation' | 'model_endpoint_reviewed' | 'applying' | 'applied' | 'revision_changed' | 'needs_reconciliation' | 'colab_offered' | 'colab_failed';
  base_revision: number;
  revision: number | null;
  preview: { resource_id?: string; address?: string; node_name?: string; site?: string; intent: ResourceChangeIntent };
  colab?: { spec: ColabSpec; runtime?: string; outcome?: 'created' | 'reused'; provider_code?: number };
  oci_service?: { container_id?: string | null; endpoint?: string | null; resource_id?: string | null; reason?: string | null };
  model_endpoint?: {
    deployment: string; offering: string; wire_model: string;
    before: { id: string; target: { endpoint: string; readiness: string } };
    after: { id: string; target: { endpoint: string; readiness: string } };
  };
  service_endpoint?: { service_id: string; source: string; target: string; readiness_endpoint: string };
  workspace_execution_review?: WorkspaceExecutionReview;
  workspace_move_review?: {
    workspace_name: string;
    address: string;
    source: { node: string; name: string; path: string };
    destination: { node: string; name: string; path: string };
    register_destination?: boolean;
  };
  workspace_migration?: { workspace_id: string; alias: string; source_resource: string; target_resource: string;
    version: { sha256: string; files: number; bytes: number }; reason?: string | null };
  can_confirm: boolean;
}
