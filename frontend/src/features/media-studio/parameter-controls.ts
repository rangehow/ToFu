/**
 * Pure schema-driven multimodal parameter state, subscription provenance
 * formatting, and cost estimation helpers (zero DOM, zero hardcoded models).
 */
import { t } from '../../i18n';
import type {
  MediaCapabilitiesCatalog,
  MediaGenerationStatus,
  MediaModality,
  MediaModelCapability,
  ParameterField,
  PricingEstimate,
  SubscriptionSource,
} from './types';

export interface ModalityPresentation {
  readonly modality: MediaModality;
  readonly label: string;
  readonly shortLabel: string;
  readonly placeholder: string;
  readonly actionLabel: string;
  readonly emptyGuide: string;
  readonly iconPaths: readonly string[];
}

export const MODALITY_ORDER: readonly MediaModality[] = ['image', 'video', 'music', 'speech'];

const MODALITY_ICONS: Readonly<Record<MediaModality, readonly string[]>> = {
  image: [
    'M3 5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5Z',
    'M8.5 10a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3Z',
    'M21 15l-5-5L5 21',
  ],
  video: [
    'M2 7a2 2 0 0 1 2-2h11a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V7Z',
    'M17 10l5-3v10l-5-3v-4Z',
  ],
  music: [
    'M9 18V5l12-2v13',
    'M9 18a3 3 0 1 1-6 0 3 3 0 0 1 6 0Z',
    'M21 16a3 3 0 1 1-6 0 3 3 0 0 1 6 0Z',
  ],
  speech: [
    'M12 2a3 3 0 0 0-3 3v7a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3Z',
    'M19 10v2a7 7 0 0 1-14 0v-2',
    'M12 19v3',
  ],
};

function modalityLabel(modality: MediaModality): string {
  switch (modality) {
    case 'image': return t('mediaStudio.modality.image');
    case 'video': return t('mediaStudio.modality.video');
    case 'music': return t('mediaStudio.modality.music');
    case 'speech': return t('mediaStudio.modality.speech');
    default: return String(modality ?? '');
  }
}

function modalityPlaceholder(modality: MediaModality): string {
  switch (modality) {
    case 'image': return t('mediaStudio.placeholder.image');
    case 'video': return t('mediaStudio.placeholder.video');
    case 'music': return t('mediaStudio.placeholder.music');
    case 'speech': return t('mediaStudio.placeholder.speech');
    default: return t('mediaStudio.placeholder.image');
  }
}

function modalityActionLabel(modality: MediaModality): string {
  switch (modality) {
    case 'image': return t('mediaStudio.action.image');
    case 'video': return t('mediaStudio.action.video');
    case 'music': return t('mediaStudio.action.music');
    case 'speech': return t('mediaStudio.action.speech');
    default: return t('mediaStudio.action.image');
  }
}

function modalityEmptyGuide(modality: MediaModality): string {
  switch (modality) {
    case 'image': return t('mediaStudio.emptyGuide.image');
    case 'video': return t('mediaStudio.emptyGuide.video');
    case 'music': return t('mediaStudio.emptyGuide.music');
    case 'speech': return t('mediaStudio.emptyGuide.speech');
    default: return t('mediaStudio.emptyGuide.image');
  }
}

function createModalityPresentation(modality: MediaModality): ModalityPresentation {
  return {
    modality,
    get label() { return modalityLabel(modality); },
    get shortLabel() { return modalityLabel(modality); },
    get placeholder() { return modalityPlaceholder(modality); },
    get actionLabel() { return modalityActionLabel(modality); },
    get emptyGuide() { return modalityEmptyGuide(modality); },
    iconPaths: MODALITY_ICONS[modality] ?? MODALITY_ICONS.image,
  };
}

export const MODALITY_META: Readonly<Record<MediaModality, ModalityPresentation>> = {
  image: createModalityPresentation('image'),
  video: createModalityPresentation('video'),
  music: createModalityPresentation('music'),
  speech: createModalityPresentation('speech'),
};

export interface GroupedParameterFields {
  primary: ParameterField[];
  advanced: ParameterField[];
  reference: ParameterField[];
}

export function splitParameterFields(model: MediaModelCapability | null | undefined): GroupedParameterFields {
  const result: GroupedParameterFields = { primary: [], advanced: [], reference: [] };
  if (!model || !Array.isArray(model.parameters)) return result;
  for (const field of model.parameters) {
    if (field.group === 'primary') result.primary.push(field);
    else if (field.group === 'reference') result.reference.push(field);
    else result.advanced.push(field);
  }
  return result;
}

export function defaultParamsForModel(
  model: MediaModelCapability | null | undefined,
  existing: Record<string, unknown> = {},
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  if (!model || !Array.isArray(model.parameters)) return out;
  for (const field of model.parameters) {
    const prev = existing[field.key];
    if (prev !== undefined && prev !== null && prev !== '') {
      if (field.control_type === 'enum' && field.options?.length) {
        const match = field.options.find((opt) => String(opt.value) === String(prev));
        if (match) {
          out[field.key] = normalizeParamValue(field, prev);
          continue;
        }
      } else {
        out[field.key] = normalizeParamValue(field, prev);
        continue;
      }
    }
    if (field.default_value !== undefined && field.default_value !== null) {
      out[field.key] = normalizeParamValue(field, field.default_value);
    } else if (field.control_type === 'enum' && field.options?.length) {
      out[field.key] = normalizeParamValue(field, field.options[0].value);
    } else if (field.control_type === 'boolean') {
      out[field.key] = false;
    }
  }
  return out;
}

export function normalizeParamValue(field: ParameterField, raw: unknown): unknown {
  if (field.control_type === 'integer') {
    const n = Number(raw);
    if (!Number.isFinite(n)) return field.default_value ?? field.min ?? 1;
    let clamped = Math.round(n);
    if (typeof field.min === 'number') clamped = Math.max(field.min, clamped);
    if (typeof field.max === 'number') clamped = Math.min(field.max, clamped);
    return clamped;
  }
  if (field.control_type === 'number') {
    const n = Number(raw);
    if (!Number.isFinite(n)) return field.default_value ?? field.min ?? 1;
    let clamped = n;
    if (typeof field.min === 'number') clamped = Math.max(field.min, clamped);
    if (typeof field.max === 'number') clamped = Math.min(field.max, clamped);
    return Number(clamped.toFixed(2));
  }
  if (field.control_type === 'boolean') {
    if (typeof raw === 'boolean') return raw;
    return raw === 'true' || raw === '1' || raw === 1;
  }
  return raw;
}

export function sourceKindLabel(kind: SubscriptionSource['source_kind']): string {
  switch (kind) {
    case 'oauth': return t('mediaStudio.source.oauth');
    case 'plan_key': return t('mediaStudio.source.planKey');
    case 'api_credit': return t('mediaStudio.source.apiCredit');
    case 'api_key': return t('mediaStudio.source.apiKey');
    case 'local': return t('mediaStudio.source.local');
    default: return t('mediaStudio.source.connected');
  }
}

export function quotaStatusBadge(source: SubscriptionSource): {
  label: string;
  tone: 'ok' | 'warn' | 'err' | 'neutral';
} {
  const pct = typeof source.quota_remaining_percent === 'number'
    ? Math.max(0, Math.min(100, Math.round(source.quota_remaining_percent)))
    : null;
  switch (source.quota_status) {
    case 'ok':
      return {
        label: pct != null ? t('mediaStudio.quota.remaining', { percent: pct }) : t('mediaStudio.quota.ok'),
        tone: 'ok',
      };
    case 'nearly_spent':
      return {
        label: source.overflow_available
          ? t('mediaStudio.quota.nearlySpentOverflow')
          : t('mediaStudio.quota.nearlySpent'),
        tone: 'warn',
      };
    case 'exhausted':
      return {
        label: source.overflow_available
          ? t('mediaStudio.quota.exhaustedOverflow')
          : t('mediaStudio.quota.exhausted'),
        tone: source.overflow_available ? 'warn' : 'err',
      };
    case 'cooldown':
      return {
        label: source.overflow_available
          ? t('mediaStudio.quota.cooldownOverflow')
          : t('mediaStudio.quota.cooldown'),
        tone: 'warn',
      };
    default:
      return { label: sourceKindLabel(source.source_kind), tone: 'neutral' };
  }
}

export function formatSubscriptionProvenance(source: SubscriptionSource | null | undefined): string {
  if (!source) return t('mediaStudio.source.unbound');
  const alias = source.account_alias ? ` (${source.account_alias})` : '';
  const kind = sourceKindLabel(source.source_kind);
  const overflow = source.overflow_available ? ` · ${t('mediaStudio.source.overflowReady')}` : '';
  return `${source.provider_name}${alias} · ${kind}${overflow}`;
}

export function formatPricingEstimate(
  estimate: PricingEstimate | null | undefined,
  params: Record<string, unknown> = {},
  promptText = '',
): string {
  if (!estimate) return '';
  if (estimate.included_in_subscription) {
    return t('mediaStudio.pricing.included');
  }
  const symbol = estimate.currency === 'CNY' ? '¥' : '$';
  if (!estimate.pricing_known || typeof estimate.unit_price !== 'number') {
    return t('mediaStudio.pricing.providerBilled');
  }
  const unitPrice = estimate.unit_price;
  const prefix = estimate.estimated ? t('mediaStudio.pricing.estimatedPrefix') : '';
  switch (estimate.unit) {
    case 'per_image': {
      const count = Math.max(1, Number(params.n ?? params.count ?? 1) || 1);
      const total = unitPrice * count;
      return count > 1
        ? t('mediaStudio.pricing.perImageMulti', {
            prefix,
            symbol,
            total: total.toFixed(3),
            count,
            unitPrice: unitPrice.toFixed(3),
          })
        : t('mediaStudio.pricing.perImageSingle', {
            prefix,
            symbol,
            unitPrice: unitPrice.toFixed(3),
          });
    }
    case 'per_second': {
      const secs = Math.max(1, Number(params.duration_s ?? 5) || 5);
      const total = unitPrice * secs;
      return t('mediaStudio.pricing.perSecond', {
        prefix,
        symbol,
        total: total.toFixed(2),
        seconds: secs,
        unitPrice: unitPrice.toFixed(2),
      });
    }
    case 'per_minute': {
      const mins = Math.max(0.25, (Number(params.duration_s ?? 30) || 30) / 60);
      const total = unitPrice * mins;
      return t('mediaStudio.pricing.perMinute', {
        prefix,
        symbol,
        total: total.toFixed(3),
        unitPrice: unitPrice.toFixed(3),
      });
    }
    case 'per_million_characters': {
      const chars = Math.max(1, promptText.trim().length || 200);
      const total = (unitPrice * chars) / 1_000_000;
      return t('mediaStudio.pricing.perMillionChars', {
        prefix,
        symbol,
        total: total.toFixed(4),
        unitPrice: unitPrice.toFixed(2),
      });
    }
    case 'per_request':
      return t('mediaStudio.pricing.perRequest', {
        prefix,
        symbol,
        unitPrice: unitPrice.toFixed(3),
      });
    case 'included_in_plan':
      return t('mediaStudio.pricing.included');
    default:
      return t('mediaStudio.pricing.providerBilled');
  }
}

export function modelsForModality(
  catalog: MediaCapabilitiesCatalog | null | undefined,
  modality: MediaModality,
): MediaModelCapability[] {
  if (!catalog || !Array.isArray(catalog.models)) return [];
  return catalog.models.filter((m) => m.modality === modality);
}

export function groupModelsByProvider(
  models: readonly MediaModelCapability[],
): Array<{ providerId: string; providerName: string; source: SubscriptionSource; models: MediaModelCapability[] }> {
  const map = new Map<string, {
    providerId: string;
    providerName: string;
    source: SubscriptionSource;
    models: MediaModelCapability[];
  }>();
  for (const model of models) {
    const key = model.provider_id || model.creator_id || 'default';
    let group = map.get(key);
    if (!group) {
      group = {
        providerId: model.provider_id,
        providerName: model.provider_name || model.provider_id,
        source: model.subscription_source,
        models: [],
      };
      map.set(key, group);
    }
    group.models.push(model);
  }
  return Array.from(map.values());
}

export interface ProgressStepView {
  key: MediaGenerationStatus;
  label: string;
  state: 'done' | 'active' | 'pending' | 'error';
}

function progressStageLabel(key: MediaGenerationStatus): string {
  switch (key) {
    case 'queued': return t('mediaStudio.stage.queued');
    case 'submitting': return t('mediaStudio.stage.submitting');
    case 'rendering': return t('mediaStudio.stage.rendering');
    case 'downloading': return t('mediaStudio.stage.downloading');
    default: return t('mediaStudio.stage.ready');
  }
}

const PROGRESS_STAGE_KEYS: readonly MediaGenerationStatus[] = [
  'queued',
  'submitting',
  'rendering',
  'downloading',
  'ready',
];

export function buildProgressSteps(status: MediaGenerationStatus): ProgressStepView[] {
  const order: Record<MediaGenerationStatus, number> = {
    queued: 0,
    submitting: 1,
    rendering: 2,
    downloading: 3,
    ready: 4,
    failed: 2,
    cancelled: 2,
  };
  const idx = order[status] ?? 0;
  return PROGRESS_STAGE_KEYS.map((key, i) => {
    const label = progressStageLabel(key);
    if (status === 'ready') return { key, label, state: 'done' };
    if (status === 'failed' || status === 'cancelled') {
      if (i < idx) return { key, label, state: 'done' };
      if (i === idx) return { key, label, state: 'error' };
      return { key, label, state: 'pending' };
    }
    if (i < idx) return { key, label, state: 'done' };
    if (i === idx) return { key, label, state: 'active' };
    return { key, label, state: 'pending' };
  });
}

export function isTerminalStatus(status: MediaGenerationStatus): boolean {
  return status === 'ready' || status === 'failed' || status === 'cancelled';
}

export function formatAudioClock(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return '00:00';
  const total = Math.floor(seconds);
  const mins = Math.floor(total / 60);
  const secs = total % 60;
  return `${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
}

/** Deterministic calm editorial waveform heights (0.18..0.95) seeded by id/text. */
export function computeWaveformBars(seedText: string, barCount = 36): number[] {
  let h = 2166136261;
  for (let i = 0; i < seedText.length; i += 1) {
    h ^= seedText.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  const bars: number[] = [];
  for (let i = 0; i < barCount; i += 1) {
    h ^= (i + 1) * 0x9e3779b1;
    h = Math.imul(h, 16777619);
    const raw = ((h >>> 0) % 1000) / 1000;
    // Gentle editorial envelope: fuller in the middle, tapered at ends.
    const pos = i / Math.max(1, barCount - 1);
    const envelope = 0.45 + 0.55 * Math.sin(Math.PI * pos);
    const amp = 0.18 + raw * 0.77 * envelope;
    bars.push(Number(amp.toFixed(3)));
  }
  return bars;
}
