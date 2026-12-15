/** Owner-routing aggregate → model-first display rows. One capability union per model; pending offerings remain provider-scoped. */
import type { ModelRoutingDocument, ReasoningControls } from '../../api/api-v1-model-routing.generated';
import type { MetadataProvenance } from '../../api/model-catalog-bundle.generated';
import { resolveProviderIdentity, providerIdentityLabel } from '../../core/provider-identity';
import { t } from '../../i18n';
import type { ExternalRuntimeCatalogEntry, PickerModel } from './types';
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
      rows.push({
        model_id, display_name: m.name?.trim() || model_id,
        provider_id: providerId, provider_name, brand,
        free_tier: Boolean(m.free), is_local_cli: true,
        external_runtime, availability: e.availability, capabilities: ['text', 'thinking'],
      });
    }
  }
  return rows;
}
export function projectModelPickerCatalog(value: ModelRoutingDocument | null | undefined,
  controls: readonly ReasoningControls[] = []): PickerModel[] {
  if (!value || value.contract_version !== 'tofu.model-routing/v2') return [];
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
  const creators = new Map((value.creators || []).map(row => [row.creator_id, row]));
  const identity = (creator: string, model: string) => JSON.stringify([creator, model]);
  const models = new Map((value.models || []).map(row => [identity(row.creator_id, row.model_id), row]));
  const supplied = new Set<string>();
  const freeOfferings = new Set<string>();
  for (const dep of value.deployments || []) {
    supplied.add(dep.offering_id);
    if (dep.free_tier) freeOfferings.add(dep.offering_id);
  }
  const pending: PickerModel[] = [];
  const automatic = new Map<string, { row: PickerModel; capabilities: Set<string> }>();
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
    const isFree = Boolean(offering.free_tier) || freeOfferings.has(offering.offering_id);
    const offeringProv = (offering as { metadata_provenance?: MetadataProvenance }).metadata_provenance;
    const upstreamDisplayName = (offering as { upstream_display_name?: string }).upstream_display_name;
    if (!model) {
      const modelId = offering.pending_model_id || '';
      pending.push({ model_id: modelId, display_name: upstreamDisplayName || '', creator_id: '', creator_name: '',
        availability: availability.get(selectionKey('', modelId, provider.provider_id, offering.offering_id)),
        offering_id: offering.offering_id, provider_id: provider.provider_id, provider_name: name,
        capabilities: offering.capabilities || [], thinking_default: (offering.capabilities || []).includes('thinking'),
        brand, routing_v2: true, pending_identity: true, unregistered: true,
        metadata_provenance: offeringProv,
        free_tier: isFree, is_local_cli: isLocalCli });
      continue;
    }
    const key = identity(model.creator_id, model.model_id);
    let entry = automatic.get(key);
    if (!entry) {
      const creator = creators.get(model.creator_id);
      const unregistered = Boolean(model.registration_state && model.registration_state !== 'ready');
      const modelProv = (model as { metadata_provenance?: MetadataProvenance }).metadata_provenance
        ?? (unregistered ? offeringProv : 'official_catalog');
      entry = { capabilities: new Set(), row: { model_id: model.model_id, display_name: model.display_name || '', creator_id: model.creator_id,
        creator_name: creator?.name || model.creator_id, offering_id: '', provider_id: '', provider_name: '自动服务商',
        availability: availability.get(selectionKey(model.creator_id, model.model_id, '', '')),
        provider_options: [], brand: model.creator_id || '', routing_v2: true, pending_identity: false,
        unregistered, metadata_provenance: modelProv, free_tier: false, is_local_cli: false } };
      automatic.set(key, entry);
    } else if (entry.row.unregistered && entry.row.metadata_provenance !== 'upstream_reported' && offeringProv === 'upstream_reported') {
      entry.row.metadata_provenance = 'upstream_reported';
    }
    for (const capability of offering.capabilities || []) entry.capabilities.add(capability);
    entry.row.provider_options!.push({ provider_id: provider.provider_id, provider_name: name,
      offering_id: offering.offering_id, brand,
      free_tier: isFree, is_local_cli: isLocalCli,
      availability: availability.get(selectionKey(model.creator_id, model.model_id, provider.provider_id, '')) });
  }
  for (const { row, capabilities } of automatic.values()) {
    row.capabilities = [...capabilities].sort(); row.thinking_default = capabilities.has('thinking');
    // Match server auto-routing priority: native HTTP/OAuth providers first,
    // local_cli providers after, alphabetical within each tier.
    row.provider_options!.sort((a, b) => {
      const cliRank = (a.is_local_cli ? 1 : 0) - (b.is_local_cli ? 1 : 0);
      if (cliRank !== 0) return cliRank;
      return a.provider_name.localeCompare(b.provider_name, undefined, { numeric: true, sensitivity: 'base' });
    });
    const opts = row.provider_options || [];
    row.free_tier = opts.length > 0 && opts.every(option => option.free_tier);
    row.is_local_cli = opts.length > 0 && opts.every(option => option.is_local_cli);
    if (!row.availability && opts.length > 0 && opts.every(option => option.availability === 'no_route')) {
      row.availability = 'no_route';
    }
  }
  return [...automatic.values()].map(entry => entry.row).concat(pending);
}
