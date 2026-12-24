/** Model-picker display contracts. Canonical routing DTOs remain generated; browser selection is injected, never owned here. */
import type { FoldableModelEntry, ModelDisplayUnit } from '../../core/model-display-fold';
import type {
  ModelRoutingModelKind,
  ModelRoutingServiceTier,
  ReasoningControls,
} from '../../api/api-v1-model-routing.generated';
import type { MetadataProvenance } from '../../api/model-catalog-bundle.generated';
type ChatAvailability = ReasoningControls['availability'];
export type ServiceTier = ModelRoutingServiceTier;
export type ChannelKind = 'api' | 'subscription' | 'local_cli';
export type ProviderHealthStatus = 'healthy' | 'cooled' | 'exhausted';
export type PickerGroupMode = 'by_creator' | 'by_provider';
export type PickerQuickFilter = 'all' | 'direct' | 'free' | 'thinking' | 'vision';
export interface ProviderHealthSummary {
  readonly status: ProviderHealthStatus;
  readonly admissible: boolean;
  readonly cooled_until_ms?: number | null;
  readonly detail?: string | null;
  readonly failure_class?: string | null;
}
export interface ModelHealthEntry {
  readonly activeIncident?: boolean;
  readonly admissible?: boolean;
  readonly cooledUntilMs?: number | null;
  readonly detail?: string | null;
  readonly failureClass?: string | null;
  readonly status?: string | null;
}
export interface ModelHealthPayload {
  readonly providers?: Readonly<Record<string, Readonly<Record<string, ModelHealthEntry>>>>;
}
export interface PickerPricing {
  readonly input: number;
  readonly output: number;
  readonly currency: 'USD' | 'CNY';
}
export interface DisabledProviderSummary {
  readonly provider_id: string;
  readonly provider_name: string;
  readonly disabled_count: number;
  readonly total_count: number;
  readonly brand?: string;
}
export interface ExternalRuntimeSelection { runtime: string; subscription: string }
export interface ExternalRuntimeCatalogEntry {
  runtime: string;
  subscription: string;
  label?: string;
  brand?: string;
  connected?: boolean;
  availability?: ChatAvailability;
  refreshing?: boolean;
  models?: ReadonlyArray<{ id: string; name?: string; free?: boolean }>;
}
export interface ProviderOption {
  provider_id: string;
  provider_name: string;
  offering_id?: string;
  brand?: string;
  availability?: ChatAvailability;
  free_tier?: boolean;
  service_tier?: ServiceTier;
  channel_kind?: ChannelKind;
  is_local_cli?: boolean;
  wire_model_ids?: readonly string[];
  context_window?: number;
  max_output_tokens?: number;
  pricing?: PickerPricing;
  has_actual_pricing?: boolean;
  reasoning_efforts?: readonly string[];
  health?: ProviderHealthSummary;
}
export interface PickerModel extends FoldableModelEntry {
  model_id: string; display_name?: string; creator_id?: string; creator_name?: string; provider_id?: string; provider_name?: string;
  offering_id?: string; brand?: string; routing_v2?: boolean; pending_identity?: boolean;
  unregistered?: boolean; metadata_provenance?: MetadataProvenance; free_tier?: boolean; is_local_cli?: boolean;
  model_kind?: ModelRoutingModelKind | string;
  service_tier?: ServiceTier;
  channel_kind?: ChannelKind;
  wire_model_ids?: readonly string[];
  has_free_option?: boolean;
  has_direct_option?: boolean;
  pinned_provider_id?: string;
  external_runtime?: ExternalRuntimeSelection;
  capabilities?: readonly string[]; thinking_default?: boolean; provider_options?: ProviderOption[];
  context_window?: number; max_output_tokens?: number; pricing?: PickerPricing;
  reasoning_efforts?: readonly string[];
  availability?: ChatAvailability;
  health?: ProviderHealthSummary;
}
export interface PickerSelection {
  modelId: string; preferredProviderId: string;
  modelRef?: { creator_id?: string; model_id?: string; provider_id?: string; offering_id?: string } | null;
  externalRuntime?: ExternalRuntimeSelection | null;
}
export interface ModelPickerPorts {
  document: Document; window: Window; list: HTMLElement;
  selection(): PickerSelection; hiddenModels(): ReadonlySet<string>; isChatModel(model: PickerModel): boolean;
  groupKey(model: PickerModel): string; groupLabel(key: string, model: PickerModel): string;
  compare?: (left: PickerModel | string, right: PickerModel | string) => number;
  fold?: (models: PickerModel[]) => ModelDisplayUnit<PickerModel>[];
  recentIds(): readonly string[]; shortName(id: string): string;
  brand(model: PickerModel): string; icon(brand: string, size: number): string;
  text(key: string, params?: Record<string, unknown>): string;
  select(model: PickerModel): unknown; openSettings(target?: 'providers' | 'selection'): void;
  restartRuntime?: () => void;
  isCoordinatorConversation?: () => boolean;
}
export function isExternalCliOnlyModel(model: PickerModel): boolean {
  if (model.external_runtime || model.is_local_cli) return true;
  const opts = model.provider_options;
  return Boolean(opts && opts.length > 0 && opts.every(option => option.is_local_cli));
}
export function isCurrentModel(model: PickerModel, selection: PickerSelection): boolean {
  if (model.model_id !== selection.modelId) return false;
  if (model.external_runtime) {
    return selection.externalRuntime?.runtime === model.external_runtime.runtime
      && selection.externalRuntime?.subscription === model.external_runtime.subscription;
  }
  if (selection.externalRuntime) return false;
  if (!model.routing_v2) return true;
  const ref = selection.modelRef;
  if (model.pending_identity) return (model.provider_id || '') === selection.preferredProviderId
    && (!ref?.offering_id || ref.offering_id === model.offering_id);
  const sameModel = (!ref?.creator_id || ref.creator_id === model.creator_id)
    && (!ref?.model_id || ref.model_id === model.model_id);
  if (!sameModel) return false;
  if (model.pinned_provider_id) {
    if (selection.preferredProviderId) {
      return selection.preferredProviderId === model.pinned_provider_id;
    }
    const primaryProvider = model.provider_options?.[0]?.provider_id;
    return !primaryProvider || primaryProvider === model.pinned_provider_id;
  }
  return true;
}
export function preferredProvider(model: PickerModel, selection: PickerSelection): string {
  return isCurrentModel(model, selection) ? selection.preferredProviderId : '';
}
