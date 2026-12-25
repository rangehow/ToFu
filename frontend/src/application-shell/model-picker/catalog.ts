/** Owner-routing aggregate → model-first display rows. One capability union per model; pending offerings remain provider-scoped. */
import type {
  ModelRoutingDocument,
  ModelRoutingInferenceProfile,
  ModelRoutingOffering,
  ModelRoutingPricing,
  ReasoningControls,
} from '../../api/api-v1-model-routing.generated';
import type { MetadataProvenance } from '../../api/model-catalog-bundle.generated';
import { CHAT_EXCLUDED_CAPS_FALLBACK } from '../../core/model-capability-taxonomy';
import {
  externalRuntimeMayCarryFreeTier,
  providerMayCarryFreeTier,
} from '../../core/model-free-policy';
import { resolveProviderIdentity, providerIdentityLabel } from '../../core/provider-identity';
import { t } from '../../i18n';
import type {
  ChannelKind,
  DisabledProviderSummary,
  ExternalRuntimeCatalogEntry,
  ModelHealthEntry,
  ModelHealthPayload,
  PickerModel,
  PickerPricing,
  ProviderHealthSummary,
  ServiceTier,
} from './types';

function parseCredentialSupplyId(supplyId: string): { providerId: string; credentialId: string; accountId: string } | null {
  if (!supplyId.startsWith('cred:')) return null;
  const rest = supplyId.slice(5);
  const afterProvider = rest.startsWith('local_cli:')
    ? rest.indexOf(':', 'local_cli:'.length)
    : rest.indexOf(':');
  if (afterProvider <= 0) return null;
  const providerId = rest.slice(0, afterProvider);
  const tail = rest.slice(afterProvider + 1);
  const acctSep = tail.indexOf(':');
  const credentialId = acctSep >= 0 ? tail.slice(0, acctSep) : tail;
  const accountId = acctSep >= 0 ? tail.slice(acctSep + 1) : '';
  return { providerId, credentialId, accountId };
}

function isActiveOutage(entry: ModelHealthEntry | null | undefined, nowMs: number): boolean {
  if (!entry || entry.admissible !== false) return false;
  if (typeof entry.cooledUntilMs === 'number' && Number.isFinite(entry.cooledUntilMs)) {
    return entry.cooledUntilMs > nowMs;
  }
  return entry.activeIncident !== false;
}

/** Aggregate live `/api/v4/dispatch/model-health` supply incidents per provider.
 * A multi-credential pool (such as OpenCode Go with multiple accounts) stays
 * healthy while at least one enabled credential has no active outage; only when
 * all enabled credentials of a provider are non-admissible is it marked
 * `exhausted` or `cooled`. */
export function summarizeProviderHealth(
  value: ModelRoutingDocument | null | undefined,
  health: ModelHealthPayload | null | undefined,
  nowMs = Date.now(),
): Map<string, ProviderHealthSummary> {
  const result = new Map<string, ProviderHealthSummary>();
  const buckets = health?.providers
    ?? (health as { data?: ModelHealthPayload } | null | undefined)?.data?.providers;
  if (!value || !buckets || typeof buckets !== 'object') return result;

  const accessProvider = new Map<string, string>();
  for (const access of value.provider_accesses || []) {
    if (access.enabled !== false && access.provider_access_id && access.provider_id) {
      accessProvider.set(access.provider_access_id, access.provider_id);
    }
  }
  const enabledCredsByProvider = new Map<string, Set<string>>();
  for (const cred of value.credentials || []) {
    if (cred.enabled === false || !cred.provider_access_id || !cred.credential_id) continue;
    const providerId = accessProvider.get(cred.provider_access_id);
    if (!providerId) continue;
    let set = enabledCredsByProvider.get(providerId);
    if (!set) {
      set = new Set<string>();
      enabledCredsByProvider.set(providerId, set);
    }
    set.add(cred.credential_id);
  }

  for (const provider of value.providers || []) {
    const providerId = provider.provider_id;
    if (!providerId) continue;
    const rawBucket = buckets[providerId]
      || (providerId.startsWith('local_cli:') ? buckets[providerId.slice('local_cli:'.length)] : undefined);
    if (!rawBucket || typeof rawBucket !== 'object') continue;

    const entries = Object.entries(rawBucket);
    const activeEntries: Array<{ key: string; entry: ModelHealthEntry; credentialId: string; accountId: string }> = [];
    const healthyAccountsByCred = new Set<string>();
    for (const [key, entry] of entries) {
      const parsed = parseCredentialSupplyId(key);
      if (parsed && parsed.providerId !== providerId) continue;
      if (!parsed && !providerId.startsWith('local_cli:')) continue;
      if (isActiveOutage(entry, nowMs)) {
        activeEntries.push({
          key,
          entry,
          credentialId: parsed?.credentialId || '',
          accountId: parsed?.accountId || '',
        });
      } else if (parsed && entry?.admissible === true && parsed.credentialId) {
        healthyAccountsByCred.add(parsed.credentialId);
      }
    }
    if (activeEntries.length === 0) continue;

    const enabledCreds = enabledCredsByProvider.get(providerId);
    if (enabledCreds && enabledCreds.size > 0) {
      // Multi-credential pool: every enabled credential must be non-admissible
      // (and not backed by another healthy sibling OAuth account on the same
      // credential) before marking the provider exhausted/cooled.
      const downedCreds = new Set(
        activeEntries
          .map(item => item.credentialId)
          .filter(id => id.length > 0 && !healthyAccountsByCred.has(id)),
      );
      const anyHealthyEnabled = [...enabledCreds].some(credId => !downedCreds.has(credId));
      if (anyHealthyEnabled) continue;
    } else if (entries.some(([, entry]) => entry?.admissible === true)) {
      continue;
    }

    let earliestUntil: number | null = null;
    let firstDetail: string | null = null;
    let firstClass: string | null = null;
    let allExhausted = true;
    for (const { entry } of activeEntries) {
      const isExhausted = entry.status === 'exhausted' || entry.failureClass === 'quota_exhausted';
      allExhausted &&= isExhausted;
      if (typeof entry.cooledUntilMs === 'number' && Number.isFinite(entry.cooledUntilMs) && entry.cooledUntilMs > nowMs) {
        earliestUntil = earliestUntil == null ? entry.cooledUntilMs : Math.min(earliestUntil, entry.cooledUntilMs);
      }
      if (!firstDetail && typeof entry.detail === 'string' && entry.detail.trim()) {
        firstDetail = entry.detail.trim();
      }
      if (!firstClass && typeof entry.failureClass === 'string' && entry.failureClass.trim()) {
        firstClass = entry.failureClass.trim();
      }
    }
    result.set(providerId, {
      status: allExhausted ? 'exhausted' : 'cooled',
      admissible: false,
      cooled_until_ms: earliestUntil,
      detail: firstDetail,
      failure_class: firstClass,
    });
  }
  return result;
}

function pickPositiveInt(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) && value > 0 ? Math.round(value) : undefined;
}

function pickPricing(raw?: ModelRoutingPricing | null): PickerPricing | undefined {
  if (!raw || typeof raw.input !== 'number' || typeof raw.output !== 'number') return undefined;
  if (!Number.isFinite(raw.input) || !Number.isFinite(raw.output)) return undefined;
  if (raw.currency !== 'USD' && raw.currency !== 'CNY') return undefined;
  return { input: raw.input, output: raw.output, currency: raw.currency };
}

function pickEfforts(profile?: ModelRoutingInferenceProfile | null): readonly string[] | undefined {
  const list = profile?.reasoning?.supported_efforts;
  if (!Array.isArray(list) || list.length === 0) return undefined;
  const clean = list.filter((item): item is string => typeof item === 'string' && item.trim().length > 0);
  return clean.length > 0 ? clean : undefined;
}

const NON_CHAT_CAP_SET = new Set<string>(CHAT_EXCLUDED_CAPS_FALLBACK);

function resolveChannelKind(
  providerId: string,
  isLocalCli: boolean,
  credKinds: ReadonlySet<string>,
): ChannelKind {
  if (isLocalCli) return 'local_cli';
  if (
    providerId.startsWith('oauth_')
    || providerId.startsWith('sub_')
    || providerId === 'opencode_go'
    || providerId.includes('token_plan')
    || providerId.includes('coding_plan')
    || credKinds.has('oauth')
    || credKinds.has('subscription')
  ) {
    return 'subscription';
  }
  return 'api';
}

function resolveOfferingServiceTier(
  offering: ModelRoutingOffering,
  channelKind: ChannelKind,
  depTiers: readonly ServiceTier[],
): ServiceTier {
  if (offering.service_tier === 'free' || offering.service_tier === 'subscription' || offering.service_tier === 'paid') {
    return offering.service_tier;
  }
  if (typeof offering.free_tier === 'boolean') {
    if (offering.free_tier) return 'free';
    return channelKind === 'api' ? 'paid' : 'subscription';
  }
  // Never taint a paid or mixed Offering as Free when only one deployment is free.
  if (depTiers.length > 0 && depTiers.every(tier => tier === 'free')) {
    return 'free';
  }
  return channelKind === 'api' ? 'paid' : 'subscription';
}

export function projectExternalRuntimeCatalog(
  runtimes: readonly ExternalRuntimeCatalogEntry[] | null | undefined,
  coveredProviderIds?: ReadonlySet<string>,
): PickerModel[] {
  if (!Array.isArray(runtimes) || !runtimes.length) return [];
  const rows: PickerModel[] = [];
  for (const e of runtimes) {
    if (!e || e.connected === false || !e.runtime || !e.subscription) continue;
    const providerId = `local_cli:${e.subscription}`;
    // Skip runtimes already reconciled into model-routing/v2 so canonical
    // models are never duplicated as a second flat CLI list.
    if (coveredProviderIds?.has(providerId)) continue;
    const provider_name = e.label?.trim() || `${e.subscription} (CLI)`;
    const brand = (e.brand || e.subscription).trim();
    const external_runtime = { runtime: e.runtime, subscription: e.subscription };
    const seen = new Set<string>();
    for (const m of e.models || []) {
      const model_id = m?.id?.trim() || '';
      if (!model_id || seen.has(model_id)) continue;
      seen.add(model_id);
      const isFree = externalRuntimeMayCarryFreeTier(e.runtime, e.subscription) && m.free === true;
      rows.push({
        model_id, display_name: m.name?.trim() || model_id,
        provider_id: providerId, provider_name, brand,
        model_kind: 'chat',
        service_tier: isFree ? 'free' : 'subscription',
        channel_kind: 'local_cli',
        free_tier: isFree, has_free_option: isFree, has_direct_option: false,
        is_local_cli: true,
        wire_model_ids: [model_id],
        external_runtime, availability: e.availability, capabilities: ['text', 'thinking'],
      });
    }
  }
  return rows;
}

export function projectModelPickerCatalog(value: ModelRoutingDocument | null | undefined,
  controls: readonly ReasoningControls[] = [],
  healthPayload?: ModelHealthPayload | null): PickerModel[] {
  if (!value || value.contract_version !== 'tofu.model-routing/v2') return [];
  const providerHealth = summarizeProviderHealth(value, healthPayload);
  // Use the server's verdict for the exact selection, not a browser
  // approximation of which visible deployments or credentials can be used.
  const selectionKey = (creator: string, model: string, provider: string, offering: string) =>
    JSON.stringify([creator, model, provider, offering]);
  const availability = new Map(controls.map(row => [
    selectionKey(row.creator_id, row.model_id, row.provider_id, row.offering_id), row.availability,
  ]));
  const providers = new Map((value.providers || []).map(row => [row.provider_id, row]));
  const accesses = new Map((value.provider_accesses || []).map(row => [row.provider_access_id, row]));
  const baseUrls = new Map<string, string[]>();
  const localCliAccessIds = new Set<string>();
  for (const connection of value.connections || []) {
    if (!connection.provider_access_id) continue;
    if (connection.protocol === 'local_cli' && connection.enabled !== false) {
      localCliAccessIds.add(connection.provider_access_id);
    }
    if (!connection.base_url) continue;
    const urls = baseUrls.get(connection.provider_access_id) || [];
    urls.push(connection.base_url);
    baseUrls.set(connection.provider_access_id, urls);
  }
  const credKindsByAccess = new Map<string, Set<string>>();
  for (const cred of value.credentials || []) {
    if (!cred.provider_access_id || cred.enabled === false) continue;
    let kinds = credKindsByAccess.get(cred.provider_access_id);
    if (!kinds) {
      kinds = new Set<string>();
      credKindsByAccess.set(cred.provider_access_id, kinds);
    }
    if (cred.kind) kinds.add(cred.kind);
  }
  const creators = new Map((value.creators || []).map(row => [row.creator_id, row]));
  const identity = (creator: string, model: string) => JSON.stringify([creator, model]);
  const models = new Map((value.models || []).map(row => [identity(row.creator_id, row.model_id), row]));
  const supplied = new Set<string>();
  const depWiresByOffering = new Map<string, string[]>();
  const depTiersByOffering = new Map<string, ServiceTier[]>();
  for (const dep of value.deployments || []) {
    supplied.add(dep.offering_id);
    if (dep.wire_model_id) {
      let wires = depWiresByOffering.get(dep.offering_id);
      if (!wires) {
        wires = [];
        depWiresByOffering.set(dep.offering_id, wires);
      }
      if (!wires.includes(dep.wire_model_id)) wires.push(dep.wire_model_id);
    }
    if (dep.service_tier === 'free' || dep.service_tier === 'subscription' || dep.service_tier === 'paid') {
      let tiers = depTiersByOffering.get(dep.offering_id);
      if (!tiers) {
        tiers = [];
        depTiersByOffering.set(dep.offering_id, tiers);
      }
      tiers.push(dep.service_tier);
    } else if (typeof dep.free_tier === 'boolean') {
      let tiers = depTiersByOffering.get(dep.offering_id);
      if (!tiers) {
        tiers = [];
        depTiersByOffering.set(dep.offering_id, tiers);
      }
      tiers.push(dep.free_tier ? 'free' : 'paid');
    }
  }
  const pending: PickerModel[] = [];
  const automatic = new Map<string, { row: PickerModel; capabilities: Set<string>; wires: Set<string> }>();
  for (const offering of value.offerings || []) {
    const access = accesses.get(offering.provider_access_id);
    const provider = access && providers.get(access.provider_id);
    if (!provider || !access?.enabled || !offering.enabled || offering.stale || !supplied.has(offering.offering_id)) continue;
    const ref = offering.identity_state === 'confirmed' && offering.model;
    const model = ref ? models.get(identity(ref.creator_id, ref.model_id)) : null;
    if (model && model.registration_state === 'disabled') continue;
    const providerIdentity = resolveProviderIdentity({
      providerId: provider.provider_id, name: provider.name,
      displayName: access.display_name, brand: provider.brand,
      baseUrls: baseUrls.get(access.provider_access_id) || [],
    });
    const name = providerIdentityLabel(providerIdentity, t);
    const brand = providerIdentity.brand;
    const isLocalCli = localCliAccessIds.has(access.provider_access_id)
      || provider.provider_id.startsWith('local_cli:');
    const credKinds = credKindsByAccess.get(access.provider_access_id) || new Set<string>();
    const channelKind = resolveChannelKind(provider.provider_id, isLocalCli, credKinds);
    const depTiers = depTiersByOffering.get(offering.offering_id) || [];
    const resolvedServiceTier = resolveOfferingServiceTier(offering, channelKind, depTiers);
    const serviceTier = (providerMayCarryFreeTier(provider.provider_id, isLocalCli)
      || resolvedServiceTier !== 'free')
      ? resolvedServiceTier
      : 'subscription';
    const isFree = serviceTier === 'free';
    const wires = depWiresByOffering.get(offering.offering_id) || [];
    const offeringProv = (offering as { metadata_provenance?: MetadataProvenance }).metadata_provenance;
    const upstreamDisplayName = (offering as { upstream_display_name?: string }).upstream_display_name;
    const offeringKind = offering.model_kind || model?.model_kind;
    const offeringCtx = pickPositiveInt(offering.context_window) ?? pickPositiveInt(model?.context_window);
    const offeringMaxOut = pickPositiveInt(offering.max_output_tokens) ?? pickPositiveInt(model?.max_output_tokens);
    const actualPricing = pickPricing(offering.actual_pricing);
    const modelPricing = pickPricing(model?.official_pricing) ?? pickPricing(model?.list_pricing);
    const offeringEfforts = pickEfforts(offering.inference_profile) ?? pickEfforts(model?.inference_profile);
    if (!model) {
      const modelId = offering.pending_model_id || '';
      pending.push({ model_id: modelId, display_name: upstreamDisplayName || '', creator_id: '', creator_name: '',
        availability: availability.get(selectionKey('', modelId, provider.provider_id, offering.offering_id)),
        offering_id: offering.offering_id, provider_id: provider.provider_id, provider_name: name,
        capabilities: offering.capabilities || [], thinking_default: (offering.capabilities || []).includes('thinking'),
        brand, routing_v2: true, pending_identity: true, unregistered: true,
        metadata_provenance: offeringProv,
        model_kind: offeringKind,
        service_tier: serviceTier,
        channel_kind: channelKind,
        wire_model_ids: wires,
        context_window: offeringCtx,
        max_output_tokens: offeringMaxOut,
        pricing: actualPricing,
        reasoning_efforts: offeringEfforts,
        free_tier: isFree,
        has_free_option: isFree,
        has_direct_option: !isLocalCli,
        is_local_cli: isLocalCli,
        ...(providerHealth.get(provider.provider_id) ? { health: providerHealth.get(provider.provider_id) } : {}) });
      continue;
    }
    const key = identity(model.creator_id, model.model_id);
    let entry = automatic.get(key);
    if (!entry) {
      const creator = creators.get(model.creator_id);
      const unregistered = Boolean(model.registration_state && model.registration_state !== 'ready');
      const modelProv = (model as { metadata_provenance?: MetadataProvenance }).metadata_provenance
        ?? (unregistered ? offeringProv : 'official_catalog');
      entry = {
        capabilities: new Set(),
        wires: new Set(),
        row: {
          model_id: model.model_id, display_name: model.display_name || '', creator_id: model.creator_id,
          creator_name: creator?.name || model.creator_id, offering_id: '', provider_id: '', provider_name: '自动服务商',
          availability: availability.get(selectionKey(model.creator_id, model.model_id, '', '')),
          provider_options: [], brand: model.creator_id || '', routing_v2: true, pending_identity: false,
          unregistered, metadata_provenance: modelProv, model_kind: model.model_kind || offering.model_kind,
          context_window: pickPositiveInt(model.context_window) ?? offeringCtx,
          max_output_tokens: pickPositiveInt(model.max_output_tokens) ?? offeringMaxOut,
          pricing: modelPricing ?? actualPricing,
          reasoning_efforts: pickEfforts(model.inference_profile) ?? offeringEfforts,
          free_tier: false, has_free_option: false, has_direct_option: false, is_local_cli: false,
        },
      };
      automatic.set(key, entry);
    } else if (entry.row.unregistered && entry.row.metadata_provenance !== 'upstream_reported' && offeringProv === 'upstream_reported') {
      entry.row.metadata_provenance = 'upstream_reported';
    }
    for (const capability of offering.capabilities || []) entry.capabilities.add(capability);
    for (const wire of wires) entry.wires.add(wire);
    entry.row.provider_options!.push({
      provider_id: provider.provider_id, provider_name: name,
      offering_id: offering.offering_id, brand,
      free_tier: isFree, service_tier: serviceTier, channel_kind: channelKind,
      is_local_cli: isLocalCli, wire_model_ids: wires,
      context_window: offeringCtx,
      max_output_tokens: offeringMaxOut,
      pricing: actualPricing ?? modelPricing,
      has_actual_pricing: Boolean(actualPricing),
      reasoning_efforts: offeringEfforts,
      availability: availability.get(selectionKey(model.creator_id, model.model_id, provider.provider_id, '')),
      ...(providerHealth.get(provider.provider_id) ? { health: providerHealth.get(provider.provider_id) } : {}),
    });
  }
  for (const { row, capabilities, wires } of automatic.values()) {
    row.capabilities = [...capabilities].sort(); row.thinking_default = capabilities.has('thinking');
    row.wire_model_ids = [...wires];
    // Match server auto-routing priority: native HTTP/OAuth providers first,
    // local_cli providers after, alphabetical within each tier (free before paid CLI within same provider).
    row.provider_options!.sort((a, b) => {
      const cliRank = (a.is_local_cli ? 1 : 0) - (b.is_local_cli ? 1 : 0);
      if (cliRank !== 0) return cliRank;
      const nameCmp = a.provider_name.localeCompare(b.provider_name, undefined, { numeric: true, sensitivity: 'base' });
      if (nameCmp !== 0) return nameCmp;
      if (a.is_local_cli && b.is_local_cli) {
        return (a.free_tier ? 0 : 1) - (b.free_tier ? 0 : 1);
      }
      return (a.free_tier ? 1 : 0) - (b.free_tier ? 1 : 0);
    });
    const opts = row.provider_options || [];
    row.free_tier = opts.length > 0 && opts.every(option => option.free_tier);
    row.has_free_option = opts.some(option => Boolean(option.free_tier));
    row.has_direct_option = opts.some(option => !option.is_local_cli);
    row.is_local_cli = opts.length > 0 && opts.every(option => option.is_local_cli);
    if (opts.length > 0) {
      row.service_tier = row.free_tier ? 'free' : opts[0].service_tier;
      row.channel_kind = opts[0].channel_kind;
    }
    if (opts.length > 0 && opts.every(option => option.health && !option.health.admissible)) {
      const earliest = opts.reduce((best, option) => {
        const cur = option.health!;
        if (!best) return cur;
        const bestMs = best.cooled_until_ms ?? Number.MAX_SAFE_INTEGER;
        const curMs = cur.cooled_until_ms ?? Number.MAX_SAFE_INTEGER;
        return curMs < bestMs ? cur : best;
      }, undefined as ProviderHealthSummary | undefined);
      if (earliest) row.health = earliest;
    }
    if (!row.availability && opts.length > 0 && opts.every(option => option.availability === 'no_route')) {
      row.availability = 'no_route';
    }
  }
  return [...automatic.values()].map(entry => entry.row).concat(pending);
}

/** Summarize enabled connected providers that still carry disabled authorized chat
 * offerings so the Chat Model Picker can guide users to enable them cleanly. */
export function projectDisabledProviderSummaries(
  value: ModelRoutingDocument | null | undefined,
): DisabledProviderSummary[] {
  if (!value || value.contract_version !== 'tofu.model-routing/v2') return [];
  const providers = new Map((value.providers || []).map(row => [row.provider_id, row]));
  const accesses = new Map((value.provider_accesses || []).map(row => [row.provider_access_id, row]));
  const baseUrls = new Map<string, string[]>();
  const activeConnAccesses = new Set<string>();
  for (const conn of value.connections || []) {
    if (!conn.provider_access_id) continue;
    if (conn.enabled !== false) activeConnAccesses.add(conn.provider_access_id);
    if (conn.base_url) {
      const urls = baseUrls.get(conn.provider_access_id) || [];
      urls.push(conn.base_url);
      baseUrls.set(conn.provider_access_id, urls);
    }
  }
  const activeCredAccesses = new Set<string>();
  for (const cred of value.credentials || []) {
    if (cred.provider_access_id && cred.enabled !== false) {
      activeCredAccesses.add(cred.provider_access_id);
    }
  }
  const supplied = new Set<string>();
  for (const dep of value.deployments || []) {
    if (dep.offering_id) supplied.add(dep.offering_id);
  }
  const identity = (creator: string, model: string) => JSON.stringify([creator, model]);
  const models = new Map((value.models || []).map(row => [identity(row.creator_id, row.model_id), row]));
  const counts = new Map<string, { provider_name: string; brand?: string; disabled: number; total: number }>();

  for (const offering of value.offerings || []) {
    if (offering.stale || !supplied.has(offering.offering_id)) continue;
    const access = accesses.get(offering.provider_access_id);
    const provider = access && providers.get(access.provider_id);
    if (!provider || !access?.enabled) continue;
    if (!activeConnAccesses.has(access.provider_access_id) || !activeCredAccesses.has(access.provider_access_id)) continue;
    const ref = offering.identity_state === 'confirmed' && offering.model;
    const model = ref ? models.get(identity(ref.creator_id, ref.model_id)) : null;
    if (model && (model.registration_state === 'disabled' || model.lifecycle === 'retired')) continue;
    const kind = offering.model_kind || model?.model_kind;
    if (kind && kind !== 'chat') continue;
    const caps = offering.capabilities || [];
    if (caps.some(cap => NON_CHAT_CAP_SET.has(cap))) continue;

    let entry = counts.get(provider.provider_id);
    if (!entry) {
      const pid = resolveProviderIdentity({
        providerId: provider.provider_id, name: provider.name,
        displayName: access.display_name, brand: provider.brand,
        baseUrls: baseUrls.get(access.provider_access_id) || [],
      });
      entry = { provider_name: providerIdentityLabel(pid, t), brand: pid.brand, disabled: 0, total: 0 };
      counts.set(provider.provider_id, entry);
    }
    entry.total += 1;
    if (!offering.enabled) entry.disabled += 1;
  }

  return [...counts.entries()]
    .filter(([, entry]) => entry.disabled > 0)
    .map(([provider_id, entry]) => ({
      provider_id,
      provider_name: entry.provider_name,
      disabled_count: entry.disabled,
      total_count: entry.total,
      brand: entry.brand,
    }))
    .sort((a, b) => b.disabled_count - a.disabled_count || a.provider_name.localeCompare(b.provider_name));
}
