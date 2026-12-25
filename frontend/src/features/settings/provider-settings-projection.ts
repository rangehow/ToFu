/** Provider Settings read model shared by cards, supply rows and the model picker.
 * Entry points consume the current editor draft; generated routing types own the
 * schema. A projection lives for one synchronous render, retains original rows
 * and source indices, and never owns persistence, credentials or mutation policy.
 */
import { providerMayCarryFreeTier } from '../../core/model-free-policy';
import type {
  ModelRoutingConnection,
  ModelRoutingCredentialMetadata,
  ModelRoutingDeployment,
  ModelRoutingDocument,
  ModelRoutingEnablementSource,
  ModelRoutingMediaPricing,
  ModelRoutingModel,
  ModelRoutingModelKind,
  ModelRoutingOffering,
  ModelRoutingPricing,
  ModelRoutingProvider,
  ModelRoutingProviderAccess,
  ModelRoutingServiceTier,
} from '../../api/api-v1-model-routing.generated';

const NON_CHAT_CAPS = new Set<string>([
  'image_gen', 'video_gen', 'audio_gen', 'embedding', 'reranking', 'transcription', 'tts',
]);

interface IndexedRoutingRow<T> {
  readonly row: T;
  readonly index: number;
}

interface ModelMetadata {
  readonly modelNames: Record<string, string>;
  readonly modelReleaseDates: Record<string, string>;
  readonly modelListPricing: Record<string, ModelRoutingPricing>;
  /** Registered media prices, else the maintained official projection. */
  readonly modelMediaPricing: Record<string, ModelRoutingMediaPricing>;
  readonly modelLifecycles: Record<string, ModelRoutingModel['lifecycle']>;
  readonly modelKinds: Record<string, ModelRoutingModelKind | string>;
  readonly modelRegistrationStates: Record<string, ModelRoutingModel['registration_state']>;
  readonly creatorNames: Record<string, string>;
}

export interface ProviderSettingsContext extends ModelMetadata {
  readonly provider: ModelRoutingProvider;
  readonly access: ModelRoutingProviderAccess;
  readonly accessIndex: number;
  readonly connections: ReadonlyArray<IndexedRoutingRow<ModelRoutingConnection>>;
  readonly credentials: ReadonlyArray<IndexedRoutingRow<ModelRoutingCredentialMetadata>>;
  readonly offerings: ReadonlyArray<IndexedRoutingRow<ModelRoutingOffering>>;
  readonly deployments: ReadonlyArray<IndexedRoutingRow<ModelRoutingDeployment>>;
}

export interface ProviderSettingsProjection {
  context(providerId: string): ProviderSettingsContext | null;
}

function indexRowsBy<T>(
  rows: ReadonlyArray<T>, key: (row: T) => string, include?: (row: T) => boolean,
) {
  const groups = new Map<string, Array<IndexedRoutingRow<T>>>();
  rows.forEach((row, index) => {
    if (include && !include(row)) return;
    const id = key(row);
    let group = groups.get(id);
    if (!group) groups.set(id, group = []);
    group.push({row, index});
  });
  return groups;
}

function catalogMetadata(
  models: ReadonlyArray<ModelRoutingModel>,
  creators: ReadonlyArray<{creator_id: string; name?: string}> = [],
): ModelMetadata {
  const modelNames: ModelMetadata['modelNames'] = {};
  const modelReleaseDates: ModelMetadata['modelReleaseDates'] = {};
  const modelListPricing: ModelMetadata['modelListPricing'] = {};
  const modelMediaPricing: ModelMetadata['modelMediaPricing'] = {};
  const modelLifecycles: ModelMetadata['modelLifecycles'] = {};
  const modelKinds: ModelMetadata['modelKinds'] = {};
  const modelRegistrationStates: ModelMetadata['modelRegistrationStates'] = {};
  const creatorNames: ModelMetadata['creatorNames'] = {};
  for (const creator of creators) {
    if (creator.creator_id) creatorNames[creator.creator_id] = creator.name || creator.creator_id;
  }
  for (const model of models) {
    const key = (model.creator_id || '') + '::' + (model.model_id || '');
    modelNames[key] = model.display_name || model.model_id;
    if (model.release_date) modelReleaseDates[key] = model.release_date;
    if (model.list_pricing) modelListPricing[key] = model.list_pricing;
    const mediaPricing = model.media_pricing || model.official_media_pricing;
    if (mediaPricing) modelMediaPricing[key] = mediaPricing;
    if (model.lifecycle) modelLifecycles[key] = model.lifecycle;
    if (model.model_kind) modelKinds[key] = model.model_kind;
    if (model.registration_state) modelRegistrationStates[key] = model.registration_state;
  }
  return {
    modelNames, modelReleaseDates, modelListPricing, modelMediaPricing,
    modelLifecycles, modelKinds, modelRegistrationStates, creatorNames,
  };
}

function deploymentsByAccess(
  document: Partial<ModelRoutingDocument>, includeAccess: (row: {provider_access_id: string}) => boolean,
) {
  const accessesByOffering = new Map<string, Set<string>>();
  for (const offering of document.offerings || []) {
    if (!includeAccess(offering)) continue;
    let accesses = accessesByOffering.get(offering.offering_id);
    if (!accesses) accessesByOffering.set(offering.offering_id, accesses = new Set());
    accesses.add(offering.provider_access_id);
  }
  const groups = new Map<string, Array<IndexedRoutingRow<ModelRoutingDeployment>>>();
  (document.deployments || []).forEach((row, index) => {
    for (const accessId of accessesByOffering.get(row.offering_id) || []) {
      let group = groups.get(accessId);
      if (!group) groups.set(accessId, group = []);
      group.push({row, index});
    }
  });
  return groups;
}

/** Build once per render; scope event reads to onlyProviderId. Create a fresh
 * view after edits or awaited work, without caching the mutable draft. */
export function createProviderSettingsProjection(
  document: Partial<ModelRoutingDocument> | null | undefined,
  onlyProviderId?: string,
): ProviderSettingsProjection {
  const value = document || {};
  const includeProvider = (row: {provider_id: string}) =>
    onlyProviderId === undefined || row.provider_id === onlyProviderId;
  const providers = indexRowsBy(value.providers || [], row => row.provider_id, includeProvider);
  const accesses = indexRowsBy(value.provider_accesses || [], row => row.provider_id, includeProvider);
  const selectedAccess = onlyProviderId === undefined ? undefined : accesses.get(onlyProviderId)?.[0]?.row;
  if (onlyProviderId !== undefined && (!providers.has(onlyProviderId) || !selectedAccess)) {
    return {context: () => null};
  }
  const includeAccess = (row: {provider_access_id: string}) =>
    !selectedAccess || row.provider_access_id === selectedAccess.provider_access_id;
  const connections = indexRowsBy(value.connections || [], row => row.provider_access_id, includeAccess);
  const credentials = indexRowsBy(value.credentials || [], row => row.provider_access_id, includeAccess);
  const offerings = indexRowsBy(value.offerings || [], row => row.provider_access_id, includeAccess);
  const deployments = deploymentsByAccess(value, includeAccess);
  const metadata = catalogMetadata(value.models || [], value.creators || []);
  return {
    context(providerId) {
      // The current card UI selects the first access for a provider. Preserve
      // that view policy; admitting or editing accesses belongs to other owners.
      const provider = providers.get(providerId)?.[0]?.row;
      const access = accesses.get(providerId)?.[0];
      if (!provider || !access) return null;
      const accessId = access.row.provider_access_id;
      return {
        provider, access: access.row, accessIndex: access.index,
        connections: connections.get(accessId) || [],
        credentials: credentials.get(accessId) || [],
        offerings: offerings.get(accessId) || [],
        deployments: deployments.get(accessId) || [],
        ...metadata,
      };
    },
  };
}

export interface ProviderSupplyRow {
  readonly offering: ModelRoutingOffering;
  readonly offeringIndex: number;
  readonly canonical: string;
  readonly displayName: string;
  readonly creatorId: string;
  readonly creatorName: string;
  readonly pending: boolean;
  readonly unregistered: boolean;
  readonly retired: boolean;
  readonly enabled: boolean;
  readonly stale: boolean;
  readonly modelKind: ModelRoutingModelKind | string;
  readonly isChat: boolean;
  readonly serviceTier: ModelRoutingServiceTier;
  readonly enablementSource?: ModelRoutingEnablementSource;
  readonly releaseDate: string;
  readonly pricing: ModelRoutingPricing | null;
  readonly catalogPrice: boolean;
  /** The Model's media reference price; Offerings carry no media price. */
  readonly mediaPricing: ModelRoutingMediaPricing | null;
  readonly wireIds: ReadonlyArray<string>;
  readonly deploymentByWire: Readonly<Record<string, number>>;
  readonly capabilities: ReadonlyArray<string>;
}

function inferTierForRow(
  offering: ModelRoutingOffering,
  providerId: string,
  credKinds: ReadonlySet<string>,
): ModelRoutingServiceTier {
  const freeAllowed = providerMayCarryFreeTier(providerId, providerId.startsWith('local_cli:'));
  if (offering.service_tier === 'free' || offering.service_tier === 'subscription' || offering.service_tier === 'paid') {
    return offering.service_tier === 'free' && !freeAllowed ? 'subscription' : offering.service_tier;
  }
  if (offering.free_tier) return freeAllowed ? 'free' : 'subscription';
  if (
    providerId.startsWith('oauth_')
    || providerId.startsWith('sub_')
    || providerId.startsWith('local_cli:')
    || providerId === 'opencode_go'
    || providerId.includes('token_plan')
    || providerId.includes('coding_plan')
    || credKinds.has('oauth')
    || credKinds.has('subscription')
    || credKinds.has('local_identity')
  ) {
    return 'subscription';
  }
  return 'paid';
}

/** Preserve supply and request-name order, including legacy disabled routes. */
export function providerSupplyRows(context: ProviderSettingsContext | null): ProviderSupplyRow[] {
  if (!context) return [];
  const byOffering = new Map<string, Array<IndexedRoutingRow<ModelRoutingDeployment>>>();
  for (const deployment of context.deployments) {
    const id = deployment.row.offering_id;
    let group = byOffering.get(id);
    if (!group) byOffering.set(id, group = []);
    group.push(deployment);
  }
  const credKinds = new Set(context.credentials.map(c => c.row.kind).filter(Boolean));
  const rows: ProviderSupplyRow[] = [];
  for (const item of context.offerings) {
    const offering = item.row;
    const pending = offering.identity_state === 'pending_identity' || !offering.model;
    const canonical = String(pending
      ? offering.pending_model_id || offering.offering_id || ''
      : offering.model?.model_id || '').trim();
    if (!canonical) continue;
    const wireIds = new Set<string>();
    const deploymentByWire: Record<string, number> = {};
    for (const deployment of byOffering.get(offering.offering_id) || []) {
      const wire = String(deployment.row.wire_model_id || '').trim();
      if (!wire || wireIds.has(wire)) continue;
      wireIds.add(wire);
      deploymentByWire[wire] = deployment.index;
    }
    const creatorId = pending ? '' : String(offering.model?.creator_id || '');
    const modelKey = pending ? '' : (creatorId + '::' + canonical);
    const displayName = pending
      ? (offering.upstream_display_name || canonical)
      : (context.modelNames[modelKey] || offering.upstream_display_name || canonical);
    const creatorName = creatorId ? (context.creatorNames[creatorId] || creatorId) : '';
    const capabilities = (offering.capabilities || []).slice();
    const modelKind = offering.model_kind || (!pending ? context.modelKinds[modelKey] : undefined) || 'chat';
    const isChat = modelKind === 'chat' && !capabilities.some(cap => NON_CHAT_CAPS.has(cap));
    const regState = !pending ? context.modelRegistrationStates[modelKey] : undefined;
    const unregistered = pending || Boolean(regState && regState !== 'ready');
    rows.push({
      offering, offeringIndex: item.index, canonical, displayName, creatorId, creatorName,
      pending, unregistered,
      retired: !pending && context.modelLifecycles[modelKey] === 'retired',
      enabled: Boolean(offering.enabled),
      stale: Boolean(offering.stale),
      modelKind,
      isChat,
      serviceTier: inferTierForRow(offering, context.provider.provider_id, credKinds),
      enablementSource: offering.enablement_source,
      releaseDate: pending ? '' : (context.modelReleaseDates[modelKey] || ''),
      pricing: pending ? null : (offering.actual_pricing || context.modelListPricing[modelKey] || null),
      catalogPrice: !pending && !offering.actual_pricing && !!context.modelListPricing[modelKey],
      mediaPricing: pending ? null : (context.modelMediaPricing[modelKey] || null),
      wireIds: [...wireIds], deploymentByWire,
      capabilities,
    });
  }
  return rows;
}

export interface ProviderSupplySummary {
  readonly providerId: string;
  readonly total: number;
  readonly enabled: number;
  readonly disabled: number;
  readonly chatTotal: number;
  readonly chatEnabled: number;
  readonly chatDisabled: number;
  readonly nonChatCount: number;
  readonly pendingCount: number;
  readonly freeCount: number;
  readonly paidCount: number;
  readonly subscriptionCount: number;
  readonly enableableDisabledIds: ReadonlyArray<string>;
  readonly rows: ReadonlyArray<ProviderSupplyRow>;
}

/** Compute authoritative supply counts and enableable disabled offering IDs for
 * one provider, strictly respecting `revocation_history` tombstones. */
export function summarizeProviderSupply(
  document: Partial<ModelRoutingDocument> | null | undefined,
  providerId: string,
): ProviderSupplySummary | null {
  const context = createProviderSettingsProjection(document, providerId).context(providerId);
  if (!context) return null;
  const rows = providerSupplyRows(context).filter(row => !row.stale && row.wireIds.length > 0);
  const enabledCredIds = context.credentials
    .filter(c => c.row.enabled !== false)
    .map(c => c.row.credential_id);
  const revokedModels = new Set<string>();
  const revokedWires = new Set<string>();
  for (const rev of document?.revocation_history || []) {
    if (rev.model_revoked) {
      revokedModels.add(`${rev.credential_id}\0${rev.creator_id}\0${rev.model_id}`);
    }
    for (const wire of rev.excluded_wire_model_ids || []) {
      revokedWires.add(`${rev.credential_id}\0${rev.creator_id}\0${rev.model_id}\0${wire.toLowerCase()}`);
    }
  }
  const isFullyRevoked = (row: ProviderSupplyRow): boolean => {
    if (!enabledCredIds.length || row.pending || !row.creatorId) return false;
    return enabledCredIds.every(credId => {
      if (revokedModels.has(`${credId}\0${row.creatorId}\0${row.canonical}`)) return true;
      return row.wireIds.length > 0 && row.wireIds.every(wire =>
        revokedWires.has(`${credId}\0${row.creatorId}\0${row.canonical}\0${wire.toLowerCase()}`),
      );
    });
  };

  let enabled = 0;
  let disabled = 0;
  let chatTotal = 0;
  let chatEnabled = 0;
  let chatDisabled = 0;
  let nonChatCount = 0;
  let pendingCount = 0;
  let freeCount = 0;
  let paidCount = 0;
  let subscriptionCount = 0;
  const enableableDisabledIds: string[] = [];

  for (const row of rows) {
    if (row.enabled) enabled++; else disabled++;
    if (row.isChat) {
      chatTotal++;
      if (row.enabled) chatEnabled++; else chatDisabled++;
    } else {
      nonChatCount++;
    }
    if (row.unregistered) pendingCount++;
    if (row.serviceTier === 'free') freeCount++;
    else if (row.serviceTier === 'paid') paidCount++;
    else subscriptionCount++;

    const modelDisabled = !row.pending
      && context.modelRegistrationStates[`${row.creatorId}::${row.canonical}`] === 'disabled';
    if (!row.enabled && row.isChat && !row.retired && !modelDisabled && !isFullyRevoked(row)) {
      enableableDisabledIds.push(row.offering.offering_id);
    }
  }

  return {
    providerId,
    total: rows.length,
    enabled,
    disabled,
    chatTotal,
    chatEnabled,
    chatDisabled,
    nonChatCount,
    pendingCount,
    freeCount,
    paidCount,
    subscriptionCount,
    enableableDisabledIds,
    rows,
  };
}

/** Staging compares raw request names; display-only trimming belongs to rows. */
export function providerWireModelIds(context: ProviderSettingsContext): Set<string> {
  return new Set(context.deployments.map(item => String(item.row.wire_model_id || '')));
}

export function providerAddableCatalogModels(
  document: Partial<ModelRoutingDocument>, context: ProviderSettingsContext,
): ModelRoutingModel[] {
  const offered = new Set<string>();
  for (const {row} of context.offerings) {
    if (row.identity_state === 'confirmed' && row.model) {
      offered.add((row.model.creator_id || '') + '::' + (row.model.model_id || ''));
    }
  }
  return (document.models || []).filter(model => model.lifecycle !== 'retired' &&
    !offered.has((model.creator_id || '') + '::' + (model.model_id || '')));
}
