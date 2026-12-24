/** Authoritative Resource Hub inventory statistics, human-first grouping, and
 *  plain-language 1-line summary helpers.
 *
 * Mirrors `packages/tofu-front-rs/host/src/routes/resources_hub/stats.rs`:
 * consumes server-computed `hub.stats` directly whenever present (zero
 * frontend guessing) and falls back cleanly only for older Homes or test
 * fixtures that omit `stats`.
 */
import { t } from '../../i18n';
import {
  CLOUD_DRIVE_SUBTYPES, isAvailableStatus, needsAttentionStatus,
  type HubCategory, type HubHealthStatus, type HubHighlights, type HubResourceItem, type HubSnapshot,
} from '../../features/devices/hub-model';

export const HUB_UI_GROUPS = [
  'compute_hosts',
  'storage_drives',
  'services_tools',
  'devices_remote',
] as const;

export type HubUiGroup = typeof HUB_UI_GROUPS[number];

export interface HubHealthStats {
  online: number;
  healthy: number;
  attention: number;
  degraded: number;
  offline: number;
  unconfigured: number;
}

export interface HubGroupCount {
  total: number;
  online: number;
  attention: number;
  offline: number;
}

export interface HubStatsByCategory {
  compute_gpu: HubGroupCount;
  hosts_ssh: HubGroupCount;
  storage_drives: HubGroupCount;
  services_tools: HubGroupCount;
  devices_remote: HubGroupCount;
}

export interface HubHumanHighlights {
  gpu_count: number;
  gpu_vram_total_gib?: number;
  gpu_vram_free_gib?: number;
  mounted_drives: number;
  connected_hosts: number;
  running_services: number;
  paired_devices: number;
  remote_access_active: boolean;
  free_models: number;
  knowledge_sources: number;
}

export interface HubInventoryStats {
  total: number;
  by_health: HubHealthStats;
  by_category: HubStatsByCategory;
  highlights: HubHumanHighlights;
}

export type HubSnapshotWithStats = HubSnapshot & {
  stats?: HubInventoryStats;
};

const HOST_NODE_SUBTYPES = new Set(['home_host', 'ssh_host', 'service_node', 'paired_server']);
const KNOWLEDGE_SUBTYPES = new Set([
  'knowledge_base', 'obsidian_vault', 'feishu_docs', 'notion', 'zotero_library', 'git_forge', 'model_hub',
]);

export function isHostNodeSubtype(subtype: string): boolean {
  return HOST_NODE_SUBTYPES.has(String(subtype ?? '').trim().toLowerCase());
}

export function isOfflineStatus(status: HubHealthStatus): boolean {
  return status === 'offline' || status === 'unconfigured';
}

export function classifyUiGroup(item: Pick<HubResourceItem, 'category' | 'subtype'>): HubUiGroup {
  const subtype = String(item?.subtype ?? '').trim().toLowerCase();
  switch (item?.category) {
    case 'compute':
      return 'compute_hosts';
    case 'nodes':
      return isHostNodeSubtype(subtype) ? 'compute_hosts' : 'devices_remote';
    case 'storage':
    case 'knowledge':
      return 'storage_drives';
    case 'subscriptions':
      return 'services_tools';
    case 'network':
      return subtype === 'remote_access' ? 'devices_remote' : 'services_tools';
    default:
      return 'services_tools';
  }
}

export function uiGroupForLegacyCategory(cat: HubCategory): HubUiGroup {
  switch (cat) {
    case 'compute':
    case 'nodes':
      return 'compute_hosts';
    case 'storage':
    case 'knowledge':
      return 'storage_drives';
    case 'subscriptions':
    case 'network':
    default:
      return 'services_tools';
  }
}

export function isUiGroup(value: string): value is HubUiGroup {
  return (HUB_UI_GROUPS as readonly string[]).includes(value);
}

function emptyGroup(): HubGroupCount {
  return { total: 0, online: 0, attention: 0, offline: 0 };
}

function recordStatus(bucket: HubGroupCount, status: HubHealthStatus): void {
  bucket.total += 1;
  if (isAvailableStatus(status)) bucket.online += 1;
  else if (needsAttentionStatus(status)) bucket.attention += 1;
  else bucket.offline += 1;
}

function positiveFinite(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) && value > 0 ? value : undefined;
}

function round1(value: number): number {
  return Math.round(value * 10) / 10;
}

function isServerStats(value: unknown): value is HubInventoryStats {
  if (!value || typeof value !== 'object') return false;
  const candidate = value as Partial<HubInventoryStats>;
  return typeof candidate.total === 'number'
    && Boolean(candidate.by_health)
    && typeof candidate.by_health?.online === 'number'
    && Boolean(candidate.by_category)
    && Boolean(candidate.by_category?.compute_gpu)
    && Boolean(candidate.highlights);
}

/** Return authoritative server-side `hub.stats`, or compute an identical
 *  fallback only when connected to an older server/fixture without `stats`. */
export function resolveHubStats(hub: HubSnapshot): HubInventoryStats {
  const serverStats = (hub as HubSnapshotWithStats).stats;
  if (isServerStats(serverStats)) return serverStats;

  const byHealth: HubHealthStats = {
    online: 0,
    healthy: 0,
    attention: 0,
    degraded: 0,
    offline: 0,
    unconfigured: 0,
  };
  const byCategory: HubStatsByCategory = {
    compute_gpu: emptyGroup(),
    hosts_ssh: emptyGroup(),
    storage_drives: emptyGroup(),
    services_tools: emptyGroup(),
    devices_remote: emptyGroup(),
  };

  let gpuCountFromItems = 0;
  let vramTotalGib = 0;
  let vramFreeGib = 0;
  let sawVramFree = false;
  let mountedDrives = 0;
  let pairedDevices = 0;
  let remoteAccessActive = Boolean(hub.summary.highlights.remote_access_active);
  let knowledgeSources = 0;

  for (const item of hub.items) {
    if (isAvailableStatus(item.status)) {
      byHealth.online += 1;
      byHealth.healthy += 1;
    } else if (needsAttentionStatus(item.status)) {
      byHealth.attention += 1;
      if (item.status === 'degraded') byHealth.degraded += 1;
    } else {
      byHealth.offline += 1;
      if (item.status === 'unconfigured') byHealth.unconfigured += 1;
    }

    if (item.category === 'compute') {
      recordStatus(byCategory.compute_gpu, item.status);
    } else if (item.category === 'nodes') {
      if (isHostNodeSubtype(item.subtype)) recordStatus(byCategory.hosts_ssh, item.status);
      else recordStatus(byCategory.devices_remote, item.status);
    } else if (item.category === 'storage' || item.category === 'knowledge') {
      recordStatus(byCategory.storage_drives, item.status);
    } else if (item.category === 'subscriptions') {
      recordStatus(byCategory.services_tools, item.status);
    } else if (item.subtype.toLowerCase() === 'remote_access') {
      recordStatus(byCategory.devices_remote, item.status);
    } else {
      recordStatus(byCategory.services_tools, item.status);
    }

    if (item.category === 'compute' && item.subtype.toLowerCase() === 'gpu_accelerator') {
      const count = positiveFinite(item.meta?.gpu_count) ?? positiveFinite(item.meta?.count) ?? 1;
      gpuCountFromItems += Math.round(count);
      const total = positiveFinite(item.meta?.vram_total_gib);
      const perDev = positiveFinite(item.meta?.vram_gib_per_device);
      if (total !== undefined) vramTotalGib += total;
      else if (perDev !== undefined) vramTotalGib += perDev * count;
      const free = positiveFinite(item.meta?.vram_free_gib);
      if (free !== undefined) {
        vramFreeGib += free;
        sawVramFree = true;
      }
    }

    if (
      item.category === 'storage'
      && item.subtype.toLowerCase() !== 'storage_engine'
      && item.enabled !== false
      && isAvailableStatus(item.status)
    ) {
      mountedDrives += 1;
    }

    if (
      item.category === 'nodes'
      && !isHostNodeSubtype(item.subtype)
      && item.enabled !== false
      && isAvailableStatus(item.status)
    ) {
      pairedDevices += 1;
    }

    if (item.category === 'network' && item.subtype.toLowerCase() === 'remote_access' && item.status === 'online') {
      remoteAccessActive = true;
    }

    if (item.category === 'knowledge' && item.enabled !== false && isAvailableStatus(item.status)) {
      knowledgeSources += 1;
    }
  }

  return {
    total: hub.items.length,
    by_health: byHealth,
    by_category: byCategory,
    highlights: {
      gpu_count: Math.max(hub.summary.highlights.gpu_count ?? 0, gpuCountFromItems),
      ...(vramTotalGib > 0 ? { gpu_vram_total_gib: round1(vramTotalGib) } : {}),
      ...(sawVramFree ? { gpu_vram_free_gib: round1(vramFreeGib) } : {}),
      mounted_drives: mountedDrives,
      connected_hosts: byCategory.hosts_ssh.online,
      running_services: byCategory.services_tools.online,
      paired_devices: pairedDevices,
      remote_access_active: remoteAccessActive,
      free_models: hub.summary.highlights.free_models ?? 0,
      knowledge_sources: knowledgeSources,
    },
  };
}

export function groupCountFor(stats: HubInventoryStats, group: HubUiGroup): HubGroupCount {
  switch (group) {
    case 'compute_hosts':
      return {
        total: stats.by_category.compute_gpu.total + stats.by_category.hosts_ssh.total,
        online: stats.by_category.compute_gpu.online + stats.by_category.hosts_ssh.online,
        attention: stats.by_category.compute_gpu.attention + stats.by_category.hosts_ssh.attention,
        offline: stats.by_category.compute_gpu.offline + stats.by_category.hosts_ssh.offline,
      };
    case 'storage_drives':
      return stats.by_category.storage_drives;
    case 'services_tools':
      return stats.by_category.services_tools;
    case 'devices_remote':
      return stats.by_category.devices_remote;
  }
}

export function uiGroupLabel(group: HubUiGroup): string {
  switch (group) {
    case 'compute_hosts': return t('devicesPage.hub.group.computeHosts');
    case 'storage_drives': return t('devicesPage.hub.group.storageDrives');
    case 'services_tools': return t('devicesPage.hub.group.servicesTools');
    case 'devices_remote': return t('devicesPage.hub.group.devicesRemote');
  }
}

function formatGibCompact(gib: number): string {
  if (gib >= 1000) return `${(gib / 1024).toFixed(1)} TB`;
  if (gib >= 10 || Math.abs(gib - Math.round(gib)) < 0.05) return `${Math.round(gib)} GB`;
  return `${gib.toFixed(1)} GB`;
}

function formatVramNumber(gib: number): string {
  return Math.abs(gib - Math.round(gib)) < 0.05 ? String(Math.round(gib)) : gib.toFixed(1);
}

/** Build calm, human-meaningful aggregate highlights without noisy pill walls. */
export function buildHighlightLines(
  stats: HubInventoryStats,
  legacy: HubHighlights,
): string[] {
  const lines: string[] = [];
  const h = stats.highlights;

  if (h.gpu_count > 0) {
    if (h.gpu_vram_total_gib && h.gpu_vram_free_gib !== undefined) {
      lines.push(t('devicesPage.hub.hlGpuVramFree', {
        count: String(h.gpu_count),
        free: formatVramNumber(h.gpu_vram_free_gib),
        total: formatVramNumber(h.gpu_vram_total_gib),
      }));
    } else if (h.gpu_vram_total_gib) {
      lines.push(t('devicesPage.hub.hlGpuVram', {
        count: String(h.gpu_count),
        vram: formatVramNumber(h.gpu_vram_total_gib),
      }));
    } else {
      lines.push(t('devicesPage.hub.hlGpuCount', { count: String(h.gpu_count) }));
    }
  }
  if (h.connected_hosts > 0) {
    lines.push(t('devicesPage.hub.hlConnectedHosts', { count: String(h.connected_hosts) }));
  }
  if (h.mounted_drives > 0) {
    lines.push(t('devicesPage.hub.hlMountedDrives', { count: String(h.mounted_drives) }));
  }
  if (h.running_services > 0) {
    lines.push(t('devicesPage.hub.hlRunningServices', { count: String(h.running_services) }));
  }
  if (h.paired_devices > 0) {
    lines.push(t('devicesPage.hub.hlPairedDevices', { count: String(h.paired_devices) }));
  }
  if (h.remote_access_active) {
    lines.push(t('devicesPage.remote.highlightLive'));
  }
  if (legacy.gdrive_connected) {
    lines.push(t('devicesPage.gdrive.highlightConnected'));
  }
  if (h.free_models > 0) {
    lines.push(t('devicesPage.hub.freeModelsShort', { count: String(h.free_models) }));
  }
  if ((legacy.companion_credits ?? 0) > 0) {
    lines.push(t('devicesPage.hub.creditsShort', { count: String(legacy.companion_credits) }));
  }
  if (h.knowledge_sources > 0) {
    lines.push(t('devicesPage.hub.knowledgeShort', { count: String(h.knowledge_sources) }));
  }
  if ((legacy.channels ?? 0) > 0) {
    lines.push(t('devicesPage.hub.channelsShort', { count: String(legacy.channels) }));
  }
  return lines;
}

function findMetricValue(item: HubResourceItem, ...labels: string[]): string | null {
  const lower = new Set(labels.map(l => l.toLowerCase()));
  for (const m of item.metrics ?? []) {
    if (lower.has(m.label.toLowerCase()) && m.value.trim()) {
      return m.value.trim();
    }
  }
  return null;
}

function stripTechnicalNoise(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return '';
  if (/^(https?|s3|oss|webdavs?|davs?|rclone|baidu|quark|alipan|postgres|mysql|redis|unix|ssh):\/\//i.test(trimmed)) {
    return '';
  }
  if (/^(\/|~\/|[a-zA-Z]:\\)/.test(trimmed)) return '';
  return trimmed;
}

/** Produce ONE calm, human-readable localized summary line for a resource card.
 *  Never dumps raw URLs, mount paths, UUIDs, probe timestamps, or JSON blobs. */
export function humanSummaryLine(item: HubResourceItem): string {
  const subtype = item.subtype.toLowerCase();
  if (item.enabled === false) {
    return [item.provider, t('devicesPage.hub.summary.paused')].filter(Boolean).join(' · ');
  }

  if (subtype === 'home_host' || subtype === 'ssh_host' || subtype === 'service_node' || subtype === 'paired_server') {
    const base = subtype === 'home_host'
      ? t('devicesPage.hub.summary.homeHost')
      : t('devicesPage.hub.summary.sshHost');
    const parts: string[] = [base];
    const cpuCores = positiveFinite(item.meta?.cpu_cores);
    if (cpuCores) {
      parts.push(t('devicesPage.hub.summary.cores', { count: String(Math.round(cpuCores)) }));
    } else {
      const cpuMetric = findMetricValue(item, 'CPU');
      const coreNum = cpuMetric ? Number(cpuMetric.replace(/[^0-9.]/g, '')) : 0;
      if (coreNum > 0) parts.push(t('devicesPage.hub.summary.cores', { count: String(Math.round(coreNum)) }));
    }
    const diskFree = positiveFinite(item.meta?.disk_free_gib);
    if (diskFree) {
      parts.push(t('devicesPage.hub.summary.freeSpace', { value: formatGibCompact(diskFree) }));
    } else {
      const ram = positiveFinite(item.meta?.memory_gib);
      if (ram) parts.push(`${formatGibCompact(ram)} RAM`);
    }
    return parts.join(' · ');
  }

  if (subtype === 'browser_extension') {
    return t('devicesPage.hub.summary.browserExt');
  }

  if (item.category === 'nodes') {
    return [t('devicesPage.hub.summary.pairedDevice'), item.location ? stripTechnicalNoise(item.location) : '']
      .filter(Boolean)
      .join(' · ');
  }

  if (subtype === 'gpu_accelerator') {
    const loc = item.location || item.provider || t('devicesPage.hub.summary.homeHost');
    const vramTotal = positiveFinite(item.meta?.vram_total_gib);
    const vramPer = positiveFinite(item.meta?.vram_gib_per_device);
    const vram = vramTotal ?? vramPer;
    if (vram) {
      return t('devicesPage.hub.summary.gpuCard', { location: loc, vram: formatGibCompact(vram) });
    }
    return t('devicesPage.hub.summary.gpuGeneric', { location: loc });
  }

  if (subtype === 'google_colab') {
    if (item.status === 'online') {
      const waiting = positiveFinite(item.meta?.waiting_allocations);
      if (waiting && waiting > 0) return t('devicesPage.hub.summary.colabWaiting');
      return t('devicesPage.hub.summary.colabOnline');
    }
    if (item.status === 'attention') return t('devicesPage.hub.summary.colabPending');
    if (item.status === 'ready') return t('devicesPage.hub.summary.colabReady');
    return t('devicesPage.hub.summary.colabUnconfigured');
  }

  if (subtype === 'google_drive' && item.source === 'google_drive') {
    if (item.status === 'online') {
      const storage = findMetricValue(item, 'Storage');
      const acct = typeof item.meta?.account_email === 'string' && item.meta.account_email
        ? item.meta.account_email
        : '';
      return [acct || t('devicesPage.hub.summary.gdriveOnline'), storage].filter(Boolean).join(' · ');
    }
    if (item.status === 'attention') return t('devicesPage.hub.summary.gdrivePending');
    if (item.status === 'ready') return t('devicesPage.hub.summary.gdriveReady');
    return t('devicesPage.hub.summary.gdriveUnconfigured');
  }

  if (subtype === 'storage_engine') {
    const backend = typeof item.meta?.backend === 'string' && item.meta.backend ? item.meta.backend : '';
    const free = findMetricValue(item, 'Free');
    const freeOnly = free ? free.split('/')[0].trim() : '';
    return [
      t('devicesPage.hub.summary.localStorage'),
      backend,
      freeOnly ? t('devicesPage.hub.summary.freeSpace', { value: freeOnly }) : '',
    ].filter(Boolean).join(' · ');
  }

  if (subtype === 'workspace') {
    return [t('devicesPage.hub.summary.workspace'), item.location ? stripTechnicalNoise(item.location) : '']
      .filter(Boolean)
      .join(' · ');
  }

  if (CLOUD_DRIVE_SUBTYPES.has(subtype)) {
    const acct = item.last_probe?.account_label?.trim() || '';
    const storage = findMetricValue(item, 'Storage');
    const mode = item.access_mode === 'read_only'
      ? t('devicesPage.hub.modeRo')
      : item.access_mode === 'read_write'
        ? t('devicesPage.hub.modeRw')
        : '';
    const parts = [acct || item.provider || t('devicesPage.hub.summary.cloudDrive'), storage || mode].filter(Boolean);
    return parts.join(' · ');
  }

  if (subtype === 'knowledge_base' || KNOWLEDGE_SUBTYPES.has(subtype) || item.category === 'knowledge') {
    const docCount = typeof item.meta?.document_count === 'number' ? item.meta.document_count : null;
    if (docCount !== null && docCount > 0) {
      return t('devicesPage.hub.summary.knowledgeDocs', { count: String(docCount) });
    }
    return [item.provider && item.provider !== item.name ? item.provider : '', t('devicesPage.hub.summary.knowledgeBase')]
      .filter(Boolean)
      .join(' · ');
  }

  if (subtype === 'remote_access') {
    return item.status === 'online'
      ? t('devicesPage.hub.summary.remoteOnline')
      : t('devicesPage.hub.summary.remoteIdle');
  }

  if (subtype === 'proxy_pool') {
    return t('devicesPage.hub.summary.proxy');
  }

  if (subtype.startsWith('channel')) {
    return [t('devicesPage.hub.summary.channel'), item.provider].filter(Boolean).join(' · ');
  }

  if (subtype === 'oauth_subscription') {
    if (item.status !== 'online') return t('devicesPage.hub.summary.subscriptionNeedsAuth');
    const remain = findMetricValue(item, 'Quota Remaining');
    return [t('devicesPage.hub.summary.subscription'), remain].filter(Boolean).join(' · ');
  }

  if (subtype === 'free_cli_pool') {
    const models = Array.isArray(item.meta?.free_models) ? item.meta.free_models.length : 0;
    return models > 0
      ? t('devicesPage.hub.summary.freePool', { count: String(models) })
      : t('devicesPage.hub.summary.freePoolSetup');
  }

  if (subtype === 'local_llm_serve' || subtype === 'ollama' || subtype === 'model_service') {
    return t('devicesPage.hub.summary.localInference');
  }

  if (subtype === 'model_provider' || subtype === 'companion_credit') {
    const countStr = findMetricValue(item, 'Models');
    const count = countStr ? Number(countStr) : 0;
    return count > 0
      ? t('devicesPage.hub.summary.modelProviderCount', { count: String(count) })
      : t('devicesPage.hub.summary.modelProvider');
  }

  if (subtype === 'mcp_server') {
    return t('devicesPage.hub.summary.mcpServer');
  }

  if (item.category === 'network') {
    return t('devicesPage.hub.summary.networkService');
  }

  const cleanSummary = stripTechnicalNoise(item.summary);
  if (item.provider && cleanSummary && cleanSummary !== item.provider) {
    return `${item.provider} · ${cleanSummary}`;
  }
  return cleanSummary || item.provider || t('devicesPage.hub.summary.networkService');
}
