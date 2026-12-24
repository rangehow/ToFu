/** Unified Resource Hub wire types and pure client-side synthesis helpers.
 *
 * Mirrors `packages/tofu-resource-fabric/src/hub.rs` (`tofu.resource-hub/v1`).
 * When a Home serves `GET /api/v4/resources/hub`, the hub surface consumes its
 * snapshot directly (and enriches live fleet RTT/pending/conflict flags from
 * `DevicesSnapshot.fleet`). On older Homes where `/hub` is absent, a pure
 * fallback projects only the already-read `FleetSources` without inventing facts.
 */
import type { DevicesSnapshot } from './live';
import type { FabricResourceCenter } from './model';

export const HUB_CATEGORIES = ['nodes', 'compute', 'storage', 'knowledge', 'network', 'subscriptions'] as const;
export type HubCategory = typeof HUB_CATEGORIES[number];

export type HubHealthStatus = 'online' | 'ready' | 'degraded' | 'offline' | 'attention' | 'unconfigured';

export type HubSourceKind =
  | 'fabric' | 'colab' | 'google_drive' | 'remote_access' | 'cloud_registry' | 'local_serve' | 'network_config'
  | 'oauth' | 'providers' | 'mcp' | 'database' | 'browser' | 'channels' | 'knowledge' | 'skills';

export type HubAccessMode = 'read_only' | 'read_write';

export type SupplyTier =
  | 'free'
  | 'local_hosted'
  | 'expiring_quota'
  | 'companion_credit'
  | 'subscription'
  | 'paid_byo';

export type ResourceStrategy = 'free_first' | 'balanced' | 'quality_first' | 'local_private';

export interface WorkerResourceGrants {
  compute: boolean;
  storage: boolean;
  network: boolean;
  isolated_browser: boolean;
  desktop_nodes: string[];
  personal_browser_domains: string[];
}

export interface ResourceCharter {
  schema: string;
  scope: string;
  strategy: ResourceStrategy;
  allow_free_external_workers: boolean;
  auto_fallback_on_free_failure: boolean;
  worker_grants: WorkerResourceGrants;
  version?: number;
  updated_at_ms: number;
}

export interface ResourceCharterPatchPayload {
  path?: string;
  strategy?: ResourceStrategy;
  allow_free_external_workers?: boolean;
  auto_fallback_on_free_failure?: boolean;
  worker_grants?: WorkerResourceGrants;
  expected_version?: number;
}

export interface SupplyHealthRecord {
  supply_id: string;
  status: 'healthy' | 'cooled' | 'exhausted' | 'evicted' | 'attention';
  failure_class?: string;
  detail?: string;
  consecutive_failures: number;
  cooled_until_ms?: number;
  last_failure_at_ms?: number;
  last_success_at_ms?: number;
  updated_at_ms: number;
}

export interface SupplyWaterfallTier {
  tier: SupplyTier;
  total: number;
  healthy: number;
  cooled: number;
  soonest_reset_at_ms?: number;
  sources: string[];
}

export interface ResourceOpportunity {
  id: string;
  kind: 'free_ready' | 'expiring_quota' | 'companion_credit' | 'idle_gpu' | 'failover_active' | 'unconfigured_free';
  title: string;
  detail: string;
  tone: 'accent' | 'info' | 'warn';
  action_kind?: string;
  action_target?: string;
}

export interface HubMetric {
  label: string;
  value: string;
  tone?: string;
  ratio?: number;
}

export interface HubProbeSnapshot {
  status: HubHealthStatus;
  probed_at_ms: number;
  latency_ms?: number;
  http_status?: number;
  detail?: string;
  account_label?: string;
  storage_used_bytes?: number;
  storage_total_bytes?: number;
  remote_drive_id?: string;
}

export interface HubActionHint {
  kind: string;
  target?: string;
}

export interface HubResourceItem {
  id: string;
  category: HubCategory;
  subtype: string;
  name: string;
  provider?: string;
  status: HubHealthStatus;
  summary: string;
  location?: string;
  endpoint?: string;
  mount_path?: string;
  access_mode?: HubAccessMode;
  linked_subscription?: string;
  metrics?: HubMetric[];
  tags?: string[];
  notes?: string;
  source: HubSourceKind;
  managed?: boolean;
  enabled?: boolean;
  has_secret?: boolean;
  credential_id?: string;
  credential_name?: string;
  version?: number;
  last_probe?: HubProbeSnapshot;
  action?: HubActionHint;
  supply_tier?: SupplyTier;
  free_quota?: boolean;
  meta?: Record<string, unknown>;
}

export interface HubCategoryCount {
  total: number;
  online: number;
  attention: number;
}

export interface HubHighlights {
  gpu_count: number;
  colab_configured: boolean;
  colab_connected: boolean;
  gdrive_configured?: boolean;
  gdrive_connected?: boolean;
  remote_access_active?: boolean;
  remote_access_url?: string;
  cloud_drives: number;
  domestic_drives?: number;
  workspaces: number;
  proxies: number;
  browsers: number;
  mcp_servers: number;
  subscriptions: number;
  model_providers: number;
  free_models?: number;
  companion_credits?: number;
  local_models?: number;
  cooled_supplies?: number;
  knowledge_sources?: number;
  channels?: number;
  local_runtimes?: number;
}

export interface HubSummary {
  total: number;
  online: number;
  attention: number;
  by_category: Record<HubCategory, HubCategoryCount>;
  highlights: HubHighlights;
}

export interface HubPresetBlueprint {
  id: string;
  category: HubCategory;
  subtype: string;
  name: string;
  provider: string;
  action_kind: string;
  supports_endpoint: boolean;
  supports_mount: boolean;
  supports_secret: boolean;
  endpoint_placeholder?: string;
  mount_placeholder?: string;
  default_subscription?: string;
  default_endpoint?: string;
  region_group?: 'cn' | 'global' | 'local' | string;
  protocol?: string;
  secret_label?: string;
  secret_placeholder?: string;
  setup_guide?: string;
  console_url?: string;
  provider_family?: string;
  native_browse?: boolean;
  badges?: string[];
}

export interface ResourceCredentialSummary {
  id: string;
  name: string;
  provider_family: string;
  kind: 'shared_secret' | 'google_oauth' | string;
  account_hint?: string;
  notes?: string;
  managed: boolean;
  linked_resource_ids: string[];
  linked_resource_names: string[];
  scopes?: string[];
  version?: number;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface ResourceCredentialCreatePayload {
  id?: string;
  name: string;
  provider_family: string;
  secret: string;
  account_hint?: string;
  notes?: string;
}

export interface ResourceCredentialPatchPayload {
  name?: string;
  provider_family?: string;
  secret?: string;
  account_hint?: string;
  notes?: string;
  expected_version?: number;
}

export function providerFamilyForSubtype(subtype: string): string {
  switch (subtype.trim().toLowerCase()) {
    case 'google_colab': case 'google_drive': case 'gdrive': case 'google': return 'google';
    case 's3_oss': case 's3': case 'oss': case 'cos': case 'r2': case 'minio': case 'obs': case 'tos': case 'kodo': return 's3_oss';
    case 'webdav': case 'nutstore': case 'cn_cloud_bridge': case 'dav': return 'webdav';
    case 'alist': case 'openlist': return 'alist';
    case 'baidu_pan': case 'baidupan': return 'baidu_pan';
    case 'quark_pan': case 'quark': return 'quark_pan';
    case 'aliyun_drive': case 'alipan': return 'aliyun_drive';
    case 'pan123': return 'pan123';
    case 'onedrive': case 'sharepoint': case 'microsoft': return 'onedrive';
    case 'dropbox': return 'dropbox';
    case 'cloud_compute': case 'cn_cloud_gpu': case 'cn_gpu_cloud': case 'gpu_cloud': return 'cloud_compute';
    case 'ollama': case 'local_llm_serve': case 'vllm': case 'lmstudio': case 'local_llm': return 'local_llm';
    case 'container_runtime': case 'docker': case 'kubernetes': return 'container_runtime';
    case 'feishu_docs': case 'feishu': case 'yuque': case 'dingtalk': case 'feishu_yuque': return 'feishu_yuque';
    case 'notion': return 'notion';
    case 'zotero_library': case 'zotero': return 'zotero';
    case 'git_forge': case 'github': case 'gitlab': case 'gitee': case 'gitea': return 'git_forge';
    case 'model_hub': case 'modelscope': case 'huggingface': return 'model_hub';
    case 'database_conn': case 'postgres': case 'postgresql': case 'mysql': case 'redis': case 'qdrant': case 'database': return 'database';
    case 'search_api': return 'search_api';
    case 'network_endpoint': return 'network_endpoint';
    default: return 'generic';
  }
}

export interface HubDiscoveryCandidate {
  id: string;
  category: HubCategory;
  subtype: string;
  name: string;
  provider: string;
  detail: string;
  endpoint?: string;
  mount_path?: string;
  access_mode?: HubAccessMode;
  already_registered: boolean;
  tags?: string[];
}

export interface CloudDriveEntry {
  id: string;
  name: string;
  path: string;
  is_folder: boolean;
  size_bytes?: number;
  mime_type?: string;
  modified_time?: string;
  web_view_link?: string;
}

export interface CloudDriveListResult {
  item_id: string;
  name: string;
  driver: string;
  path: string;
  query: string;
  writable: boolean;
  files: CloudDriveEntry[];
}

export interface CloudDriveReadResult {
  file: CloudDriveEntry;
  binary: boolean;
  size_bytes: number;
  truncated?: boolean;
  content?: string | null;
}

export interface CloudDriveWriteResult {
  path: string;
  id?: string;
  bytes_written: number;
  is_folder: boolean;
  ok: boolean;
}

export interface CloudDriveImportKnowledgeResult {
  item_id: string;
  name: string;
  path: string;
  imported_count: number;
  duplicate_count: number;
  error_count: number;
  indexed: Array<{ id?: string; name?: string; duplicate?: boolean }>;
  errors: Array<{ name: string; error: string }>;
}

export interface ProbeAllResult {
  probed: number;
  online: number;
  attention: number;
  offline: number;
  results: Array<{
    id: string;
    name: string;
    item: HubResourceItem;
    probe: HubProbeSnapshot;
  }>;
}

export interface HubSnapshot {
  schema: string;
  generated_at_ms: number;
  rev: number;
  can_manage: boolean;
  summary: HubSummary;
  sources: Record<string, string>;
  items: HubResourceItem[];
  presets: HubPresetBlueprint[];
  credentials?: ResourceCredentialSummary[];
  supply_waterfall?: SupplyWaterfallTier[];
  opportunities?: ResourceOpportunity[];
  resilience?: SupplyHealthRecord[];
  charter?: ResourceCharter;
}

export interface CustomResourceCreatePayload {
  id?: string;
  category: HubCategory;
  subtype: string;
  name: string;
  provider?: string;
  endpoint?: string;
  mount_path?: string;
  region?: string;
  access_mode?: HubAccessMode;
  linked_subscription?: string;
  tags?: string[];
  notes?: string;
  enabled?: boolean;
  secret?: string;
  credential_id?: string;
  save_credential_name?: string;
}

export interface CustomResourcePatchPayload extends Partial<Omit<CustomResourceCreatePayload, 'id' | 'credential_id'>> {
  credential_id?: string | null;
  clear_secret?: boolean;
  expected_version?: number;
}

export const DOMESTIC_DRIVE_SUBTYPES = new Set([
  'baidu_pan', 'quark_pan', 'aliyun_drive', 'pan123', 'nutstore', 'alist',
  'tianyi_cloud', 'pan115', 'xunlei_pan', 'uc_drive', 'mobile_cloud',
]);

export const CLOUD_DRIVE_SUBTYPES = new Set([
  ...DOMESTIC_DRIVE_SUBTYPES,
  'cloud_drive', 'google_drive', 'webdav', 's3_oss', 'onedrive', 'dropbox',
  'icloud_drive', 'rclone', 'nfs_smb', 'local_dir',
]);

export function isAvailableStatus(status: HubHealthStatus): boolean {
  return status === 'online' || status === 'ready';
}

export function needsAttentionStatus(status: HubHealthStatus): boolean {
  return status === 'attention' || status === 'degraded';
}

export function emptyCategoryCounts(): Record<HubCategory, HubCategoryCount> {
  return {
    nodes: { total: 0, online: 0, attention: 0 },
    compute: { total: 0, online: 0, attention: 0 },
    storage: { total: 0, online: 0, attention: 0 },
    knowledge: { total: 0, online: 0, attention: 0 },
    network: { total: 0, online: 0, attention: 0 },
    subscriptions: { total: 0, online: 0, attention: 0 },
  };
}

export function emptyHighlights(): HubHighlights {
  return {
    gpu_count: 0,
    colab_configured: false,
    colab_connected: false,
    gdrive_configured: false,
    gdrive_connected: false,
    remote_access_active: false,
    cloud_drives: 0,
    domestic_drives: 0,
    workspaces: 0,
    proxies: 0,
    browsers: 0,
    mcp_servers: 0,
    subscriptions: 0,
    model_providers: 0,
    knowledge_sources: 0,
    channels: 0,
    local_runtimes: 0,
  };
}

export function summarizeHubItems(items: readonly HubResourceItem[], baseHighlights?: Partial<HubHighlights>): HubSummary {
  const by_category = emptyCategoryCounts();
  const highlights: HubHighlights = { ...emptyHighlights(), ...baseHighlights };
  let total = 0;
  let online = 0;
  let attention = 0;
  let drives = 0;
  let domesticDrives = 0;
  let knowledgeSources = 0;

  for (const item of items) {
    total += 1;
    const ok = isAvailableStatus(item.status);
    const att = needsAttentionStatus(item.status);
    if (ok) online += 1;
    if (att) attention += 1;
    const bucket = by_category[item.category];
    if (bucket) {
      bucket.total += 1;
      if (ok) bucket.online += 1;
      if (att) bucket.attention += 1;
    }
    if (item.category === 'storage' && item.status !== 'unconfigured' && CLOUD_DRIVE_SUBTYPES.has(item.subtype)) {
      drives += 1;
      if (DOMESTIC_DRIVE_SUBTYPES.has(item.subtype)) domesticDrives += 1;
    }
    if (item.category === 'knowledge' && item.status !== 'unconfigured') {
      knowledgeSources += 1;
    }
  }
  if (!baseHighlights?.cloud_drives) highlights.cloud_drives = drives;
  if (!baseHighlights?.domestic_drives) highlights.domestic_drives = domesticDrives;
  if (!baseHighlights?.knowledge_sources) highlights.knowledge_sources = knowledgeSources;

  return { total, online, attention, by_category, highlights };
}

export function isValidHubSnapshot(value: unknown): value is HubSnapshot {
  if (!value || typeof value !== 'object') return false;
  const candidate = value as Partial<HubSnapshot>;
  return Array.isArray(candidate.items)
    && Boolean(candidate.summary)
    && typeof candidate.summary === 'object'
    && Boolean(candidate.summary?.by_category);
}

/** Pure fallback projection when a Home does not yet serve `GET /api/v4/resources/hub`. */
export function projectHubFromDevicesSnapshot(snapshot: DevicesSnapshot): HubSnapshot {
  const rawHub = snapshot.sources?.hub?.state === 'ok' ? snapshot.sources.hub.value : null;
  const serverHub = isValidHubSnapshot(rawHub) ? rawHub : null;
  if (serverHub) {
    // Reconcile pending/conflict paired nodes from the live fleet so attention counts never lag.
    const existingIds = new Set(serverHub.items.map(item => item.id));
    const extra: HubResourceItem[] = [];
    for (const row of snapshot.fleet?.rows ?? []) {
      if (row.kind === 'self' || row.kind === 'browser') continue;
      if (!row.nodeId) continue;
      const itemId = `node:${row.nodeId}`;
      if (existingIds.has(itemId)) continue;
      const status: HubHealthStatus = row.state === 'online' ? 'online'
        : row.state === 'pending' || row.state === 'conflict' ? 'attention' : 'offline';
      extra.push({
        id: itemId,
        category: 'nodes',
        subtype: row.kind === 'server' ? 'paired_server' : 'paired_computer',
        name: row.name,
        provider: 'Tofu Node',
        status,
        summary: row.system || row.route || row.state,
        location: row.route || undefined,
        metrics: row.rttMs !== null ? [{ label: 'RTT', value: `${Math.round(row.rttMs)} ms` }] : [],
        tags: [row.kind],
        source: 'fabric',
        managed: false,
        enabled: true,
        action: { kind: 'open_device', target: row.key },
      });
    }
    if (!extra.length) return serverHub;
    const mergedItems = [...serverHub.items, ...extra];
    return {
      ...serverHub,
      items: mergedItems,
      summary: summarizeHubItems(mergedItems, serverHub.summary.highlights),
    };
  }

  const items: HubResourceItem[] = [];
  const highlights = emptyHighlights();
  const fabric = snapshot.sources?.fabric?.state === 'ok' ? snapshot.sources.fabric.value : null;
  const center: FabricResourceCenter | null = fabric?.resource_center ?? null;

  for (const row of snapshot.fleet?.rows ?? []) {
    const status: HubHealthStatus = row.state === 'online' ? 'online'
      : row.state === 'pending' || row.state === 'conflict' ? 'attention' : 'offline';
    if (row.kind === 'browser') highlights.browsers += 1;
    items.push({
      id: row.key === 'self' ? 'node:home' : row.key,
      category: 'nodes',
      subtype: row.kind === 'self' ? 'home_host' : row.kind === 'browser' ? 'browser_extension' : `paired_${row.kind}`,
      name: row.name,
      provider: row.kind === 'self' ? 'Tofu Home' : row.kind === 'browser' ? 'Browser Bridge' : 'Tofu Node',
      status,
      summary: [row.system, row.route].filter(Boolean).join(' · ') || row.state,
      location: row.route || undefined,
      metrics: row.rttMs !== null ? [{ label: 'RTT', value: `${Math.round(row.rttMs)} ms` }] : [],
      tags: [row.kind],
      source: row.kind === 'browser' ? 'browser' : 'fabric',
      managed: false,
      enabled: true,
      action: { kind: 'open_device', target: row.key },
    });
  }

  if (center) {
    for (const node of center.nodes) {
      for (const [idx, acc] of (node.compute?.accelerators ?? []).entries()) {
        highlights.gpu_count += acc.count;
        items.push({
          id: `gpu:${node.id}:${idx}`,
          category: 'compute',
          subtype: 'gpu_accelerator',
          name: `${acc.count}× ${acc.model || acc.kind}`,
          provider: node.name,
          status: node.online ? 'online' : 'offline',
          summary: acc.memory_gib_per_device ? `${acc.kind.toUpperCase()} · ${acc.memory_gib_per_device} GiB` : acc.kind,
          location: node.name,
          source: 'fabric',
          managed: false,
          enabled: true,
          tags: ['gpu'],
          action: { kind: 'observe_node', target: node.id },
        });
      }
    }
    for (const ws of center.workspaces) {
      highlights.workspaces += 1;
      const primary = ws.bindings.find(b => b.primary) ?? ws.bindings[0];
      items.push({
        id: `workspace:${ws.id}`,
        category: 'storage',
        subtype: 'workspace',
        name: ws.name,
        provider: 'Tofu Workspace',
        status: 'online',
        summary: `${ws.bindings.length} binding(s)`,
        endpoint: primary?.uri,
        access_mode: ws.bindings.some(b => b.mode === 'read_write') ? 'read_write' : 'read_only',
        source: 'fabric',
        managed: false,
        enabled: true,
        tags: ['workspace'],
        action: { kind: 'ask_chat', target: primary?.uri ?? ws.name },
      });
    }
    for (const net of center.network_resources ?? []) {
      const online = (net.providers ?? []).filter(p => p.online).length;
      items.push({
        id: `network:${net.kind}:${net.id}`,
        category: 'network',
        subtype: net.kind,
        name: net.name,
        provider: 'Tofu Network',
        status: online > 0 || net.access.length > 0 ? 'online' : 'offline',
        summary: net.address,
        endpoint: net.address,
        source: 'fabric',
        managed: false,
        enabled: true,
        tags: ['fabric_network'],
        action: { kind: 'ask_chat', target: net.address },
      });
    }
  }

  return {
    schema: 'tofu.resource-hub/v1',
    generated_at_ms: snapshot.syncedAt ?? Date.now(),
    rev: fabric?.rev ?? 0,
    can_manage: fabric?.can_manage === true,
    summary: summarizeHubItems(items, highlights),
    sources: {},
    items,
    presets: [],
  };
}
