/** Owner-routing aggregate → model-first display rows. One capability union per model; pending offerings remain provider-scoped. */
import type { ModelRoutingDocument, ReasoningControls } from '../../api/api-v1-model-routing.generated';
import { resolveProviderIdentity, providerIdentityLabel } from '../../core/provider-identity';
import { t } from '../../i18n';
import type { ExternalRuntimeCatalogEntry, PickerModel } from './types';
export function projectExternalRuntimeCatalog(
  runtimes: readonly ExternalRuntimeCatalogEntry[] | null | undefined,
): PickerModel[] {
  if (!Array.isArray(runtimes) || !runtimes.length) return [];
  const rows: PickerModel[] = [];
  for (const e of runtimes) {
    if (!e || e.connected === false || !e.runtime || !e.subscription) continue;
    const provider_name = e.label?.trim() || `${e.subscription} (CLI)`;
    const brand = (e.brand || e.subscription).trim();
    const external_runtime = { runtime: e.runtime, subscription: e.subscription };
    const seen = new Set<string>();
    for (const m of e.models || []) {
      const model_id = m?.id?.trim() || '';
      if (!model_id || seen.has(model_id)) continue;
      seen.add(model_id);
      rows.push({
        model_id, display_name: (m.name?.trim() || model_id) + (m.free ? ' · Free' : ''),
        provider_id: `local_cli:${e.subscription}`, provider_name, brand,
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
  for (const connection of value.connections || []) {
    if (!connection.provider_access_id || !connection.base_url) continue;
    const urls = baseUrls.get(connection.provider_access_id) || [];
    urls.push(connection.base_url);
    baseUrls.set(connection.provider_access_id, urls);
  }
  const creators = new Map((value.creators || []).map(row => [row.creator_id, row]));
  const identity = (creator: string, model: string) => JSON.stringify([creator, model]);
  const models = new Map((value.models || []).map(row => [identity(row.creator_id, row.model_id), row]));
  const supplied = new Set((value.deployments || []).map(row => row.offering_id));
  const pending: PickerModel[] = [];
  const automatic = new Map<string, { row: PickerModel; capabilities: Set<string> }>();
  for (const offering of value.offerings || []) {
    const access = accesses.get(offering.provider_access_id);
    const provider = access && providers.get(access.provider_id);
    if (!provider || !access?.enabled || !offering.enabled || offering.stale || !supplied.has(offering.offering_id)) continue;
    const ref = offering.identity_state === 'confirmed' && offering.model;
    const model = ref ? models.get(identity(ref.creator_id, ref.model_id)) : null;
    const providerIdentity = resolveProviderIdentity({
      providerId: provider.provider_id, name: provider.name,
      displayName: access.display_name, brand: provider.brand,
      baseUrls: baseUrls.get(access.provider_access_id) || [],
    });
    const name = providerIdentityLabel(providerIdentity, t);
    const brand = providerIdentity.brand;
    if (!model) {
      const modelId = offering.pending_model_id || '';
      pending.push({ model_id: modelId, creator_id: '', creator_name: '',
        availability: availability.get(selectionKey('', modelId, provider.provider_id, offering.offering_id)),
        offering_id: offering.offering_id, provider_id: provider.provider_id, provider_name: name,
        capabilities: offering.capabilities || [], thinking_default: (offering.capabilities || []).includes('thinking'),
        brand, routing_v2: true, pending_identity: true });
      continue;
    }
    const key = identity(model.creator_id, model.model_id);
    let entry = automatic.get(key);
    if (!entry) {
      const creator = creators.get(model.creator_id);
      entry = { capabilities: new Set(), row: { model_id: model.model_id, display_name: model.display_name || '', creator_id: model.creator_id,
        creator_name: creator?.name || model.creator_id, offering_id: '', provider_id: '', provider_name: '自动服务商',
        availability: availability.get(selectionKey(model.creator_id, model.model_id, '', '')),
        provider_options: [], brand: model.creator_id || '', routing_v2: true, pending_identity: false } };
      automatic.set(key, entry);
    }
    for (const capability of offering.capabilities || []) entry.capabilities.add(capability);
    entry.row.provider_options!.push({ provider_id: provider.provider_id, provider_name: name,
      offering_id: offering.offering_id, brand,
      availability: availability.get(selectionKey(model.creator_id, model.model_id, provider.provider_id, '')) });
  }
  for (const { row, capabilities } of automatic.values()) {
    row.capabilities = [...capabilities].sort(); row.thinking_default = capabilities.has('thinking');
    row.provider_options!.sort((a, b) => a.provider_name.localeCompare(b.provider_name, undefined, { numeric: true, sensitivity: 'base' }));
  }
  return [...automatic.values()].map(entry => entry.row).concat(pending);
}
